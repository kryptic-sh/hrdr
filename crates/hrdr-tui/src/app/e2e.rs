//! End-to-end TUI tests.
//!
//! These drive a real [`App`] against a **mock OpenAI-compatible server** — no
//! network, no live model — through the same seams the event loop uses
//! (`on_key` for input, `on_turn_msg` for streamed agent events), then render to
//! a ratatui [`TestBackend`] and assert on the visible buffer. It's a child
//! module of `app`, so it reaches `App`'s private methods and fields directly.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Position;
use ratatui::style::Color;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use super::{Action, App, Entry, EntryKind, LoginModal, StatusBarMode, TurnMsg};
use crate::ui;
use hrdr_agent::AgentConfig;

mod ask;
mod jail;
mod messaging;
mod notices;
mod statusline;
mod title;
mod usage;

/// Stand-in for the binary's `art.txt` (the TUI takes the art from its caller).
const TEST_LOGO: &str = "██   ██ ██████  ██████  ██████\n██   ██ ██   ██ ██   ██ ██   ██\n███████ ██████  ██   ██ ██████\n██   ██ ██   ██ ██   ██ ██   ██\n██   ██ ██   ██ ██████  ██   ██";

// ---------------------------------------------------------------------------
// Mock OpenAI-compatible server
// ---------------------------------------------------------------------------

/// A scripted reply the mock server returns for one `chat/completions` call.
#[derive(Clone)]
enum MockReply {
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
}

/// A tiny in-process HTTP server speaking just enough of the OpenAI API for the
/// client: `GET …/models` and a streamed (SSE) `POST …/chat/completions`.
/// Replies are popped from a queue per chat request (defaulting to a short text
/// once the queue drains). Runs until dropped.
struct MockServer {
    base_url: String,
    requests: Arc<std::sync::atomic::AtomicUsize>,
    /// The chat-completions bodies, in request order — what the model was
    /// actually handed, for a test that has to prove a message reached it.
    bodies: Arc<Mutex<Vec<String>>>,
    _handle: tokio::task::JoinHandle<()>,
}

impl MockServer {
    async fn start(replies: Vec<MockReply>) -> Self {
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

    fn request_count(&self) -> usize {
        self.requests.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The chat-completions bodies, in request order.
    fn bodies(&self) -> Vec<String> {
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

/// `max_model_len` is vLLM's non-standard context-window field, which the client
/// reads to fill the status bar's "X of Y".
const MOCK_CONTEXT_WINDOW: u32 = 4096;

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

// ---------------------------------------------------------------------------
// Test harness
// ---------------------------------------------------------------------------

/// Drives an [`App`] against a [`MockServer`] without the crossterm event loop.
struct Harness {
    app: App,
    rx: mpsc::Receiver<TurnMsg>,
    _mock: MockServer,
    _tmp: tempfile::TempDir,
}

impl Harness {
    const DEFAULT_WIDTH: u16 = 90;
    const DEFAULT_HEIGHT: u16 = 30;

    async fn new(replies: Vec<MockReply>) -> Self {
        Self::with_max_steps(replies, 50).await
    }

    async fn with_max_steps(replies: Vec<MockReply>, max_steps: usize) -> Self {
        Self::build(replies, max_steps, hrdr_tools::SandboxMode::None, false).await
    }

    /// A harness whose session is confined for real, with nothing writable to
    /// the agent at all: session mode `read` AND a read-only scope, because
    /// `effective_sandbox` floors a write-capable agent at `write` (see its
    /// decision table).
    ///
    /// Only for tests *about* the sandbox — see the `sandbox: None` reasoning in
    /// [`Harness::build`] for why every other test pins it off. `cfg(unix)` because
    /// its only caller is, and on Windows an uncalled helper is a `-D warnings`
    /// failure the Linux build cannot see.
    #[cfg(unix)]
    async fn read_only_sandbox() -> Self {
        Self::build(vec![], 50, hrdr_tools::SandboxMode::Read, true).await
    }

    /// A session opened the way a **declined** directory opens: jailed. Both
    /// arguments are needed — `effective_sandbox` floors a write-capable agent at
    /// `write`, so `Jail` only survives on a read-only agent, which is exactly
    /// what `main`'s `TrustGate::Jail` arm sets.
    async fn jailed(replies: Vec<MockReply>) -> Self {
        Self::build(replies, 50, hrdr_tools::SandboxMode::Jail, true).await
    }

    async fn build(
        replies: Vec<MockReply>,
        max_steps: usize,
        sandbox: hrdr_tools::SandboxMode,
        read_only: bool,
    ) -> Self {
        Self::build_with(replies, max_steps, sandbox, read_only, |_| {}).await
    }

    /// [`Harness::build`] with the config open to the caller — for a test that
    /// needs a launch identity this mock does not serve, or a provider table that
    /// resolves a `/model` switch back to the mock (a switch re-resolves the
    /// endpoint from the provider, never from `base_url`).
    async fn build_with(
        replies: Vec<MockReply>,
        max_steps: usize,
        sandbox: hrdr_tools::SandboxMode,
        read_only: bool,
        configure: impl FnOnce(&mut AgentConfig),
    ) -> Self {
        Self::build_with_ui(replies, max_steps, sandbox, read_only, configure, |_| {}).await
    }

    /// [`Harness::build_with`] with the UI config open to the caller — for a test
    /// that needs a non-default display setting.
    async fn build_with_ui(
        replies: Vec<MockReply>,
        max_steps: usize,
        sandbox: hrdr_tools::SandboxMode,
        read_only: bool,
        configure: impl FnOnce(&mut AgentConfig),
        configure_ui: impl FnOnce(&mut hrdr_app::UiConfig),
    ) -> Self {
        // A harnessed app is a REAL app: it autosaves sessions, appends to the input
        // history, persists a `/timestamps` toggle, records a `/model` pick. Every one
        // of those lands under `$HOME` — which, in a test binary, is the throwaway
        // sandbox `hrdr-test-support`'s ctor installed before `main` ever ran. Nothing
        // to call here: the floor is already not the developer's home.
        let mock = MockServer::start(replies).await;
        let tmp = tempfile::tempdir().unwrap();
        let mut config = AgentConfig {
            base_url: mock.base_url.clone(),
            model: "local://test-model".parse().unwrap(),
            cwd: tmp.path().to_path_buf(),
            context_window: Some(1000),
            max_steps,
            // A TUI e2e test asserts on what the terminal shows, so its
            // transcript must not depend on what the *host* can confine with.
            // Under the shipped default (`Write`) the first shell command an
            // agent runs on a machine with no OS sandbox — CI's Windows and
            // macOS runners, any Linux without Landlock — queues a degradation
            // notice, which folds into the transcript as an extra entry and
            // scrolls the rows these tests assert on out of the viewport. Worse,
            // that queue is process-global and first-come-first-served, so under
            // a plain `cargo test` (one process, tests in parallel — what the
            // leak-guard step runs) the notice earned by one test lands in
            // whichever *other* test's turn loop drains it first. `None` is the
            // honest setting here: none of these tests is about OS confinement
            // (that lives in hrdr-tools' and hrdr-agent's own tests), and it
            // makes every one of them behave identically on every platform.
            sandbox,
            read_only,
            ..Default::default()
        };
        configure(&mut config);
        let mut ui = hrdr_app::UiConfig {
            auto_resume: false, // never pick up the developer's real sessions
            // The frames these tests assert on are text and colour: pin both
            // decisions so a runner's locale or a set `NO_COLOR` cannot change
            // what is drawn. A test that wants the fallback overrides these.
            glyph_mode: Some("unicode".to_string()),
            color: Some("always".to_string()),
            ..Default::default()
        };
        configure_ui(&mut ui);
        let mut app = App::new(config, ui, TEST_LOGO).unwrap();
        let rx = app.rx.take().expect("fresh app has its receiver");
        Self {
            app,
            rx,
            _mock: mock,
            _tmp: tmp,
        }
    }

    /// A harness on which the hosted `zen` provider is [`offline_zen`]: a test whose
    /// resume switches onto `zen://` probes nothing on the network.
    async fn with_offline_zen(replies: Vec<MockReply>) -> Self {
        Self::build_with(
            replies,
            50,
            hrdr_tools::SandboxMode::None,
            false,
            offline_zen,
        )
        .await
    }

    /// A harness whose status row is drawn by the built-in section layout.
    /// hudr's embedded bar is the default renderer, so every test that asserts
    /// the native sections, their truncate/wrap modes or the clickable count
    /// asks for `native` here.
    async fn native() -> Self {
        Self::build_with_ui(
            vec![],
            50,
            hrdr_tools::SandboxMode::None,
            false,
            |_| {},
            |ui| ui.statusbar_renderer = Some("native".to_string()),
        )
        .await
    }

    fn press(&mut self, code: KeyCode) {
        self.app.on_key(KeyEvent::new(code, KeyModifiers::empty()));
    }

    fn ctrl(&mut self, c: char) {
        self.app
            .on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }

    /// Ctrl+Enter, dispatched the way the event loop dispatches it: the key asks
    /// for a flush and the driver performs it (it has to await the reaped turn).
    async fn ctrl_enter(&mut self) {
        let action = self
            .app
            .on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
        assert!(
            matches!(action, Action::Flush),
            "Ctrl+Enter is the flush chord"
        );
        self.app.interrupt_and_flush().await;
    }

    fn type_str(&mut self, s: &str) {
        for c in s.chars() {
            self.press(KeyCode::Char(c));
        }
    }

    /// Type `msg`, press Enter, then pump agent events until the turn settles.
    async fn submit(&mut self, msg: &str) {
        self.type_str(msg);
        self.press(KeyCode::Enter);
        self.pump().await;
    }

    /// Drain turn messages until an `ask` modal is open and backed by a live
    /// queued request. Bounded so a missing ask fails the test instead of
    /// hanging. Never use `pump` while an ask is open: the tool keeps the turn
    /// running until answered or cancelled.
    async fn await_ask(&mut self) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if self.app.ask_open() {
                    return;
                }
                let msg = self.rx.recv().await.expect("turn channel closed");
                self.app.on_turn_msg(msg);
            }
        })
        .await
        .expect("the ask modal opened within 10s");
    }

    /// Pump agent events until the transcript shows `name`'s call open (started,
    /// not done) — the point at which its tool task exists, so whatever the test
    /// does next is what decides that task's fate.
    async fn await_tool_start(&mut self, name: &str) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                while let Ok(msg) = self.rx.try_recv() {
                    self.app.on_turn_msg(msg);
                }
                let started = self.app.transcript().iter().any(|e| {
                    matches!(&e.kind, EntryKind::Tool { name: tool, done, .. } if tool == name && !done)
                });
                if started {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the tool started within 10s");
    }

    /// Let a `/model` switch LAND: drain until switch preparation completes after
    /// releasing the agent lock.
    ///
    /// The chrome is deliberately not written on the keystroke any more. Settling a
    /// switch can need a network round-trip (confirming a ChatGPT entitlement the
    /// cached list cannot vouch for), and a switch that is then refused must leave the
    /// status bar exactly where the agent stayed — so the display only ever follows
    /// the agent, one message later. The real event loop drains that message; a test
    /// that switches has to as well.
    async fn settle_switch(&mut self) {
        let mut failed = false;
        while let Some(msg) = self.rx.recv().await {
            let completion = match &msg {
                TurnMsg::SwitchComplete(_, _, completion) => Some(completion.succeeded),
                _ => None,
            };
            let error = failed && matches!(msg, TurnMsg::System(_));
            self.app.on_turn_msg(msg);
            if completion == Some(true) || error {
                return;
            }
            failed |= completion == Some(false);
        }
    }

    /// Hand the app one agent event as a running turn would.
    ///
    /// A turn records the event on the agent's own entry and then wakes the
    /// frontend ([`hrdr_agent::AgentRegistry::start_turn`]) — the transcript, the
    /// counters and the turn clock all come from that record, for every agent. A
    /// test that fabricates an event without a turn behind it has to do both, or it
    /// is exercising a path that does not exist.
    fn inject(&mut self, ev: hrdr_agent::AgentEvent) {
        self.app.registry.record(hrdr_agent::MAIN_KEY, &ev);
        self.app.on_turn_msg(TurnMsg::Event(ev));
    }

    /// Drain the turn channel until the agent is idle **and** nothing it sent is
    /// still queued.
    ///
    /// The flag alone is not the end of the turn: a turn marks its own agent idle
    /// as it finishes (`RunGuard`), and its closing `Done` — plus anything still
    /// behind it — is already in the channel by then. Stopping at the flag would
    /// leave the frontend's end-of-turn work (the stats line, the autosave, a
    /// queued message's relaunch) undone. The relaunch is why this loops: draining
    /// can start the next turn.
    async fn pump(&mut self) {
        loop {
            while self.app.running() {
                match self.rx.recv().await {
                    Some(msg) => self.app.on_turn_msg(msg),
                    None => break,
                }
            }
            while let Ok(msg) = self.rx.try_recv() {
                self.app.on_turn_msg(msg);
            }
            if !self.app.running() {
                return;
            }
        }
    }

    /// Wait for the session save the last turn/tool round enqueued to land.
    ///
    /// Saves serialize + write on a spawned task, so the session file may not be
    /// current (or, before its first write, may not exist) when a turn settles —
    /// a test that reads it must drain until the coalescer's `SaveDone` clears
    /// the in-flight flag. Processes every message it drains, exactly as the
    /// real loop would.
    async fn save_drain(&mut self) {
        while self.app.save_in_flight || self.app.pending_save.is_some() {
            match self.rx.recv().await {
                Some(msg) => self.app.on_turn_msg(msg),
                None => break,
            }
        }
    }

    /// Drain turn messages until one matches `pred`, applying each as it goes
    /// (the real loop's order). Bounded so a watcher event or off-thread walk
    /// that never arrives fails the test instead of hanging it.
    async fn wait_for(&mut self, what: &str, pred: impl Fn(&TurnMsg) -> bool) {
        let wait = async {
            loop {
                let msg = self.rx.recv().await.expect("turn channel closed");
                let done = pred(&msg);
                self.app.on_turn_msg(msg);
                if done {
                    return;
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), wait)
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    /// Render the whole UI to a [`TestBackend`] and flatten it to text.
    fn render(&mut self) -> String {
        self.render_h(Self::DEFAULT_HEIGHT)
    }

    /// Render the whole UI to a [`TestBackend`] of the given height — the
    /// layout probe (e.g. the todo-panel cut-off at short terminals) renders
    /// at every height rather than the fixed [`Self::DEFAULT_HEIGHT`] default.
    fn render_h(&mut self, height: u16) -> String {
        buffer_to_string(&self.frame_h(height))
    }

    /// Render the whole UI to a [`TestBackend`] of the given width and
    /// [`Self::DEFAULT_HEIGHT`], flattened to text.
    fn render_w(&mut self, width: u16) -> String {
        buffer_to_string(&self.frame_at(width, Self::DEFAULT_HEIGHT))
    }

    /// Render the whole UI to a [`TestBackend`] and hand back the painted
    /// buffer, for a test that asserts on styles or geometry rather than text.
    fn frame(&mut self) -> Buffer {
        self.frame_h(Self::DEFAULT_HEIGHT)
    }

    fn frame_h(&mut self, height: u16) -> Buffer {
        self.frame_at(Self::DEFAULT_WIDTH, height)
    }

    fn frame_at(&mut self, width: u16, height: u16) -> Buffer {
        let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
        term.draw(|f| ui::draw(f, &mut self.app)).unwrap();
        term.backend().buffer().clone()
    }
}

/// A closed local port: nothing listens on port 1, so a probe of it is refused at
/// once instead of reaching a hosted provider.
const OFFLINE_ENDPOINT: &str = "http://127.0.0.1:1/v1";

/// Define `zen` as a `[providers.zen]` table on [`OFFLINE_ENDPOINT`]. A switch onto
/// a `zen://` model re-derives its window, and with the built-in endpoint that
/// means a probe of opencode.ai from inside a test.
fn offline_zen(config: &mut AgentConfig) {
    config.providers.insert(
        "zen".to_string(),
        hrdr_agent::ProviderConfig {
            base_url: OFFLINE_ENDPOINT.to_string(),
            remote: Some(false),
            ..Default::default()
        },
    );
}

/// Click a cell: press *and* release, which is what the transcript's own hit
/// targets answer to (a release after movement is a select-to-copy drag).
fn click_at(app: &mut App, column: u16, row: u16) {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        app.on_mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::empty(),
        });
    }
}

fn buffer_to_string(buf: &Buffer) -> String {
    let area = buf.area;
    let mut out = String::new();
    for y in 0..area.height {
        for x in 0..area.width {
            if let Some(cell) = buf.cell(Position::new(x, y)) {
                out.push_str(cell.symbol());
            }
        }
        out.push('\n');
    }
    out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn idle_logo_redraws_on_timer_only_while_its_glyphs_are_visible() {
    use crate::tui::{Wake, wait_for_event};
    use std::time::{Duration, Instant};

    let mut h = Harness::new(vec![]).await;
    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    let mut events = futures_util::stream::pending();
    let mut ticker = tokio::time::interval(Duration::from_millis(ui::SPINNER_FRAME_MS));
    let deadline = Duration::from_secs(3);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(h.app.logo_visible);

    // Consume the interval's immediate first tick before measuring periodic
    // redraws. Both input sources stay pending throughout these waits.
    assert!(matches!(
        tokio::time::timeout(
            deadline,
            wait_for_event(&h.app, &mut events, &mut h.rx, &mut ticker)
        )
        .await
        .expect("visible logo must wake the production event wait"),
        Wake::Animation
    ));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let logo_colors = |buf: &Buffer| {
        buf.content
            .chunks(buf.area.width as usize)
            .flat_map(|row| &row[..row.len() - 1])
            .filter(|cell| cell.symbol() == "█")
            .map(|cell| cell.fg)
            .collect::<Vec<_>>()
    };
    let initial = logo_colors(term.backend().buffer());
    assert!(
        !initial.is_empty(),
        "the draw must contain actual logo cells"
    );
    let started = Instant::now();
    let mut draws = 0;
    let mut changed = false;
    while started.elapsed() < deadline && (draws < 2 || !changed) {
        assert!(matches!(
            tokio::time::timeout(
                deadline,
                wait_for_event(&h.app, &mut events, &mut h.rx, &mut ticker)
            )
            .await
            .expect("periodic animation wake without keyboard input"),
            Wake::Animation
        ));
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        draws += 1;
        changed |= logo_colors(term.backend().buffer()) != initial;
    }
    assert!(
        draws >= 2 && changed,
        "periodic draws must change logo foregrounds"
    );
    assert!(started.elapsed() >= Duration::from_millis(ui::SPINNER_FRAME_MS));

    h.app
        .push_entry(Entry::now(EntryKind::Notice("offscreen\n".repeat(80))));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(!h.app.logo_visible);
    assert!(logo_colors(term.backend().buffer()).is_empty());
    assert!(
        tokio::time::timeout(
            Duration::from_millis(ui::SPINNER_FRAME_MS * 3),
            wait_for_event(&h.app, &mut events, &mut h.rx, &mut ticker),
        )
        .await
        .is_err(),
        "an offscreen logo must not wake the loop"
    );

    // Existing non-logo animations still enable the same timer wait.
    for compacting in [true, false] {
        h.app
            .registry
            .update(hrdr_agent::MAIN_KEY, |e| e.compacting = compacting);
        *h.app.todos.lock().unwrap() = if compacting {
            Vec::new()
        } else {
            vec![hrdr_agent::Todo {
                id: 1,
                content: "working".into(),
                status: "in_progress".into(),
                evidence: None,
                waits_on: None,
            }]
        };
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        assert!(!h.app.logo_visible);
        assert!(matches!(
            tokio::time::timeout(
                deadline,
                wait_for_event(&h.app, &mut events, &mut h.rx, &mut ticker)
            )
            .await
            .expect("non-logo animation still wakes the loop"),
            Wake::Animation
        ));
    }
    h.app.todos.lock().unwrap().clear();
    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(h.app.logo_visible, "scrolling back restores eligibility");
    let mut empty = Terminal::new(TestBackend::new(0, 0)).unwrap();
    empty.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        !h.app.logo_visible,
        "an empty frame clears the previous visibility"
    );
}

#[tokio::test]
async fn idle_logo_overlays_do_not_suppress_production_wait() {
    use crate::tui::{Wake, wait_for_event};
    use std::time::Duration;

    let mut h = Harness::new(vec![]).await;
    let mut events = futures_util::stream::pending();
    let mut ticker = tokio::time::interval(Duration::from_millis(ui::SPINNER_FRAME_MS));
    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let glyphs = |buf: &Buffer| {
        buf.content
            .chunks(buf.area.width as usize)
            .flat_map(|row| &row[..row.len() - 1])
            .filter(|cell| cell.symbol() == "█")
            .count()
    };
    assert!(glyphs(term.backend().buffer()) > 0);
    h.type_str("/help");
    h.press(KeyCode::Enter);
    assert!(h.app.popup.is_some());
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert_eq!(glyphs(term.backend().buffer()), 0);
    assert!(matches!(
        tokio::time::timeout(
            Duration::from_secs(3),
            wait_for_event(&h.app, &mut events, &mut h.rx, &mut ticker),
        )
        .await
        .expect("a fully covered above-fold logo must wake the production wait"),
        Wake::Animation
    ));
    assert!(h.app.logo_visible);

    // Overlay symbols do not change the transcript's animation eligibility.
    h.app.popup.as_mut().unwrap().text = "█".repeat(82).repeat(20);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(glyphs(term.backend().buffer()) > 0);
    assert!(h.app.logo_visible);
    assert!(matches!(
        tokio::time::timeout(
            Duration::from_secs(3),
            wait_for_event(&h.app, &mut events, &mut h.rx, &mut ticker),
        )
        .await
        .expect("same-symbol overlays must not suppress the production timer"),
        Wake::Animation
    ));

    // A full-page popup covers the logo on a wide frame too — the page is the
    // whole transcript area, not a centered box — and the overlay still does
    // not suppress the animation eligibility the production wait runs on.
    let mut wide = Terminal::new(TestBackend::new(140, 30)).unwrap();
    h.app.popup.as_mut().unwrap().text = "overlay".into();
    wide.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert_eq!(glyphs(wide.backend().buffer()), 0);
    assert!(h.app.logo_visible);
    assert!(matches!(
        tokio::time::timeout(
            Duration::from_secs(3),
            wait_for_event(&h.app, &mut events, &mut h.rx, &mut ticker),
        )
        .await
        .expect("a page covering the logo must not suppress the production timer"),
        Wake::Animation
    ));
    h.app.popup = None;
    wide.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(glyphs(wide.backend().buffer()) > 0);
}

#[tokio::test]
async fn logo_visibility_excludes_details_whitespace_and_clipped_columns() {
    let mut h = Harness::new(vec![]).await;
    h.app.logo = "██";
    h.app
        .push_entry(Entry::now(EntryKind::Notice("tail\n".repeat(80))));
    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(h.app.logo_visible);
    h.app.scroll_offset = h.app.max_scroll - 2;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(buffer_to_string(term.backend().buffer()).contains("provider"));
    assert!(!h.app.logo_visible, "header details are not logo glyphs");

    h.app.scroll_offset = h.app.max_scroll;
    h.app.logo = "   ";
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(!h.app.logo_visible, "whitespace cannot animate");
    h.app.logo = TEST_LOGO;
    for (width, visible) in [(2, false), (8, true)] {
        let mut narrow = Terminal::new(TestBackend::new(width, 30)).unwrap();
        h.app.scroll_offset = usize::MAX;
        narrow.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        assert_eq!(h.app.logo_visible, visible, "width {width}");
    }
}

/// A block's padding row may carry the left bar (`┃`). Strip it before asking
/// whether the row is blank.
fn without_bar(row: &str) -> &str {
    row.trim_start_matches(crate::ui::BORDER_BAR).trim()
}

/// A PRIVATE `sessions_dir()` and user config, empty when taken, for the duration of
/// one test — for the tests that assert on exactly what they wrote there, and would
/// otherwise read a *sibling test's* files as their own.
///
/// This is no longer about the developer's files, and it is not what stands between a
/// test and `~/.local/share/hrdr`: `hrdr-test-support`'s ctor moved `$HOME` and the XDG
/// roots to a throwaway directory before `main`, for every test in the binary, with
/// nothing to call and nothing to remember. But that sandbox is ONE root shared by every
/// test in the process, and cargo runs them in parallel — a test asserting on what it
/// wrote needs a root its siblings are not also using. That is this guard's only
/// remaining job.
///
/// The root is private, not sealed: the lock only serializes tests that take it, so a
/// sibling that does not can still resolve its paths into this root while it is set
/// (see the drop below). Under `cargo test`, where every test is a thread of one
/// process, that happens. Assert on this test's own cwd directory, never on a listing
/// of the whole store (`list_sessions` reads every cwd's directory).
///
/// It hands the root back on drop: `XDG_DATA_HOME` / `XDG_CONFIG_HOME` are process-
/// global, so a test holding a private root holds the lock while it does, and must not
/// leave the vars pointing at a temp dir that is about to be deleted.
pub(super) fn isolated_data_home() -> DataHomeGuard {
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // A previous test's panic must not poison the lock for everyone else.
    let guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = hrdr_test_support::tempdir();
    // SAFETY: the lock above serializes every writer of these vars.
    unsafe { std::env::set_var("XDG_DATA_HOME", tmp.path()) };
    unsafe { std::env::set_var("XDG_CONFIG_HOME", tmp.path()) };
    DataHomeGuard {
        _lock: guard,
        tmp: Some(tmp),
    }
}

/// The lifetime of a private data home: holds the env lock and the temp dir, and puts
/// the process-wide roots back when the test ends.
pub(super) struct DataHomeGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    tmp: Option<tempfile::TempDir>,
}

impl Drop for DataHomeGuard {
    fn drop(&mut self) {
        let (data, config, _cache) = hrdr_test_support::user_state_dirs();
        // SAFETY: the lock is still held (it is dropped after this), so no other test
        // is writing these vars.
        unsafe {
            std::env::set_var("XDG_DATA_HOME", data);
            std::env::set_var("XDG_CONFIG_HOME", config);
        }
        // The root is left on disk rather than deleted, and that is the point.
        //
        // These vars are process-global while the lock is only held by tests that
        // ASK for a private root, so a sibling test running in parallel resolves
        // its session path into this directory without ever taking the lock.
        // `Session::save` creates the directory and then writes into it; delete
        // the root between those two steps and that sibling's autosave fails with
        // ENOENT, it pushes a "conversation is not safely stored" notice into its
        // transcript, and any assertion of that test's on-screen rows shifts by
        // three lines. That was a real, rare failure of
        // `read_only_tool_calls_run_concurrently_in_order`, and nothing about it
        // was a bug in autosave.
        //
        // Restoring the vars above closes the window for paths resolved *after*
        // this point; deferring the directory's removal closes it for the ones
        // already resolved. The directory must outlive the process's last
        // sibling test — which is exactly how long `defer_tempdir` keeps it:
        // it is removed at process exit rather than accumulating in /tmp run
        // after run (the old "the OS reclaims it" assumption was wrong; tmpfs
        // only clears on reboot).
        if let Some(tmp) = self.tmp.take() {
            hrdr_test_support::defer_tempdir(tmp);
        }
    }
}

#[tokio::test]
async fn plain_message_gets_a_streamed_reply() {
    let mut h = Harness::new(vec![MockReply::Text(
        "Hello from the mock model.".to_string(),
    )])
    .await;
    h.submit("hi there").await;
    let screen = h.render();
    // The user's message and the assistant's streamed reply both render.
    assert!(
        screen.contains("hi there"),
        "user message missing:\n{screen}"
    );
    assert!(
        screen.contains("Hello from the mock model."),
        "assistant reply missing:\n{screen}"
    );
    // The turn finished — not stuck "running".
    assert!(!h.app.running());
}

#[tokio::test]
async fn tool_call_runs_the_tool_then_finishes() {
    // First reply asks to write a todo; the follow-up turn ends with text.
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "todo_create".to_string(),
            args: r#"{"items":[{"content":"write more tests","status":"in_progress"}]}"#
                .to_string(),
        },
        MockReply::Text("Added the todo.".to_string()),
    ])
    .await;
    h.submit("make a plan").await;
    // The tool call and the final text are asserted on the **transcript**, not
    // on the rendered buffer: by the time this turn settles its tool block has
    // already scrolled off the top of a 30-row terminal (the same trap
    // `parallel_tool_calls_in_one_turn_all_run` notes below), so a `contains` on
    // the screen only ever passed by way of the words in the final assistant
    // text — and any extra entry the session picks up (a system notice) pushed
    // that off too, failing the test for a reason that has nothing to do with
    // the tool round-trip it is checking.
    let kinds: Vec<&EntryKind> = h.app.transcript().iter().map(|e| &e.kind).collect();
    let tools: Vec<&str> = kinds
        .iter()
        .filter_map(|k| match k {
            EntryKind::Tool { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(tools, ["todo_create"], "the todo tool ran: {kinds:?}");
    // The follow-up turn's text — proof the round-trip drove a second call.
    assert!(
        kinds
            .iter()
            .any(|k| matches!(k, EntryKind::Assistant(t) if t == "Added the todo.")),
        "final reply missing: {kinds:?}"
    );
    // The todo panel is fixed chrome at the bottom of the frame, so it shows
    // the item whatever the scrollback is doing.
    let screen = h.render();
    assert!(
        screen.contains("write more tests"),
        "todo item missing:\n{screen}"
    );
    assert!(!h.app.running());
}

/// The user entries in the transcript, in order.
fn user_entries(h: &Harness) -> Vec<String> {
    h.app
        .transcript()
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::User(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}

/// The note `/goal keep releases green` sends the agent.
const GOAL_NOTE: &str = "The user set the goal: keep releases green";

/// How many times `needle` occurs in `body`.
fn occurrences(body: &str, needle: &str) -> usize {
    body.matches(needle).count()
}

/// An idle `/goal <text>` sets the goal to the text at once, and the
/// one note telling the agent opens a turn — reaching the model once, as a
/// note, not as a message the user typed.
#[tokio::test]
async fn an_idle_slash_goal_sets_the_goal_and_opens_a_turn_with_one_note() {
    let mut replies = vec![MockReply::Text("Noted.".to_string())];
    replies.extend((0..4).map(|i| MockReply::Text(format!("spare {i}"))));
    let mut h = Harness::new(replies).await;
    // Render first, so the pane's goal is the agent's own.
    h.render();

    h.type_str("/goal keep releases green");
    h.press(KeyCode::Enter);
    assert_eq!(
        *h.app.goal.lock().unwrap(),
        Some(hrdr_agent::Goal::new("keep releases green".to_string())),
        "set at once, to exactly the text"
    );
    assert!(h.app.running(), "the note opened a turn");

    h.pump().await;
    let bodies = h._mock.bodies();
    assert_eq!(occurrences(&bodies[0], GOAL_NOTE), 1, "{}", bodies[0]);
    let last = bodies.last().unwrap();
    assert_eq!(occurrences(last, GOAL_NOTE), 1, "delivered once: {last}");
    assert!(
        user_entries(&h).is_empty(),
        "the note is not a user message: {:?}",
        user_entries(&h)
    );
    assert_eq!(h.app.queued_commands(), 0);
}

/// A harness whose first turn ("hello") runs a tool round, so a `/goal` typed
/// once the tool has started lands while that turn runs. Spare text replies
/// follow, so the goal reminder's extra round never goes unanswered.
async fn harness_behind_a_running_turn() -> Harness {
    let mut replies = vec![
        MockReply::ToolCall {
            name: "nonexistent_tool".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("first turn done".to_string()),
    ];
    replies.extend((0..4).map(|i| MockReply::Text(format!("spare {i}"))));
    let mut h = Harness::new(replies).await;
    h.render();
    h.type_str("hello");
    h.press(KeyCode::Enter);
    h.wait_for("the tool call", |msg| {
        matches!(
            msg,
            TurnMsg::Event(hrdr_agent::AgentEvent::ToolStart { .. })
        )
    })
    .await;
    h
}

/// `/goal <text>` while a turn runs sets the goal at once and tells the agent
/// by the same note an idle `/goal` sends: the very next request of the running
/// turn carries it, once, and no other turn opens and no command is queued.
#[tokio::test]
async fn a_busy_slash_goal_reaches_the_running_turns_next_request_once() {
    if no_user_shell() {
        return;
    }
    // The turn's tool round runs long enough for `/goal` to land inside it, so
    // the next request is the first one that can carry the note.
    let mut replies = vec![
        MockReply::ToolCall {
            name: "shell".to_string(),
            args: r#"{"command":"sleep 2"}"#.to_string(),
        },
        MockReply::Text("first turn done".to_string()),
    ];
    replies.extend((0..4).map(|i| MockReply::Text(format!("spare {i}"))));
    let mut h = Harness::new(replies).await;
    h.render();
    h.type_str("hello");
    h.press(KeyCode::Enter);
    h.await_tool_start("shell").await;
    h.type_str("/goal keep releases green");
    h.press(KeyCode::Enter);
    assert_eq!(
        *h.app.goal.lock().unwrap(),
        Some(hrdr_agent::Goal::new("keep releases green".to_string())),
        "set at once, while the turn runs"
    );
    assert_eq!(h.app.queued_commands(), 0, "nothing is queued as a command");
    h.render();
    assert!(
        h.app.pending().is_empty() && h.app.panes.main().pending.is_empty(),
        "the waiting note is not listed as a queued message"
    );

    let mut turns_ended = 0;
    let wait = async {
        loop {
            let msg = h.rx.recv().await.expect("turn channel closed");
            if matches!(msg, TurnMsg::Done(..)) {
                turns_ended += 1;
            }
            h.app.on_turn_msg(msg);
            if !h.app.running() && h.app.turn_handle.is_none() {
                return;
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), wait)
        .await
        .expect("the turn ends");
    assert_eq!(turns_ended, 1, "the note opened no turn of its own");
    let bodies = h._mock.bodies();
    assert_eq!(occurrences(&bodies[0], GOAL_NOTE), 0, "{}", bodies[0]);
    assert_eq!(
        occurrences(&bodies[1], GOAL_NOTE),
        1,
        "the request after the tool round carries it: {}",
        bodies[1]
    );
    let last = bodies.last().unwrap();
    assert_eq!(occurrences(last, GOAL_NOTE), 1, "delivered once: {last}");
    assert_eq!(user_entries(&h), vec!["hello".to_string()]);
    assert!(h.app.pending().is_empty());
}

/// A turn that ends on a text answer with no round boundary after `/goal`
/// leaves the note queued; once that end is handled, the note opens the next
/// turn, as any input queued that late does.
#[tokio::test]
async fn a_note_left_when_the_turn_ends_without_another_round_opens_the_next_turn() {
    let mut replies = vec![MockReply::Text("Noted.".to_string())];
    replies.extend((0..4).map(|i| MockReply::Text(format!("spare {i}"))));
    let mut h = Harness::new(replies).await;
    h.render();
    // A turn in flight whose model has already answered: no round boundary
    // will come to take the note.
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("/goal keep releases green");
    h.press(KeyCode::Enter);
    assert_eq!(h._mock.request_count(), 0, "nothing reached the model yet");

    h.app.on_turn_msg(TurnMsg::Done(None));
    assert!(h.app.running(), "the note opened the next turn");
    h.pump().await;
    let bodies = h._mock.bodies();
    assert_eq!(occurrences(&bodies[0], GOAL_NOTE), 1, "{}", bodies[0]);
    let last = bodies.last().unwrap();
    assert_eq!(occurrences(last, GOAL_NOTE), 1, "delivered once: {last}");
}

/// Cancelling the turn before its next round drops the note with the
/// cancelled turn — it never lands in the composer — and the goal stays set.
#[tokio::test]
async fn cancelling_before_the_note_is_taken_drops_it_and_keeps_the_goal() {
    let mut h = harness_behind_a_running_turn().await;
    h.type_str("/goal keep releases green");
    h.press(KeyCode::Enter);

    h.app.cancel_turn();
    assert!(h.app.pending().is_empty(), "nothing is left queued");
    assert_eq!(
        h.app.editor.content(),
        "",
        "the note is not the user's draft"
    );
    assert_eq!(
        *h.app.goal.lock().unwrap(),
        Some(hrdr_agent::Goal::new("keep releases green".to_string()))
    );
}

#[tokio::test]
async fn goal_rows_render_above_todo_rows_in_the_todo_panel() {
    let mut h = Harness::new(vec![
        MockReply::ToolCalls(vec![
            (
                "goal_set".to_string(),
                r#"{"content":"keep releases green"}"#.to_string(),
            ),
            (
                "todo_create".to_string(),
                r#"{"items":[{"content":"write more tests","status":"in_progress"}]}"#.to_string(),
            ),
        ]),
        MockReply::Text("Tracked.".to_string()),
    ])
    .await;

    h.submit("track work").await;

    let screen = h.render();
    let goal_line = screen
        .lines()
        .find(|line| line.contains("○ /goal active"))
        .unwrap_or_else(|| panic!("goal row missing:\n{screen}"));
    // One compact row: the intention itself is not on it.
    assert!(
        !goal_line.contains("keep releases green"),
        "the row carries no goal text: {goal_line}"
    );
    let goal_at = screen.find("○ /goal active").unwrap();
    let todo_at = screen
        .find("write more tests")
        .unwrap_or_else(|| panic!("todo row missing:\n{screen}"));
    assert!(
        goal_at < todo_at,
        "goal row must render above todo row:\n{screen}"
    );
}

/// Clicking the panel's `/goal` row is the same implementation as a bare
/// `/goal`: the goal itself lives in the popup, not the panel.
#[tokio::test]
async fn clicking_the_goal_row_opens_the_goal_popup() {
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "goal_set".to_string(),
            args: r#"{"content":"keep releases green"}"#.to_string(),
        },
        MockReply::Text("Tracked.".to_string()),
    ])
    .await;
    h.submit("track work").await;
    // The first render is what adopts the agent's goal onto the pane.
    let screen = h.render();
    let row = (0..30)
        .find(|&y| {
            screen
                .lines()
                .nth(y as usize)
                .is_some_and(|l| l.contains("○ /goal active"))
        })
        .unwrap_or_else(|| panic!("goal row missing:\n{screen}"));

    click_at(&mut h.app, 2, row);

    let popup = h.app.popup.as_ref().expect("the goal popup is open");
    assert_eq!(popup.text, "goal — pending\n\n○ keep releases green");
}

/// No goal means no goal row: the panel is the tasks alone.
#[tokio::test]
async fn no_goal_means_no_goal_row() {
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "todo_create".to_string(),
            args: r#"{"items":[{"content":"write more tests","status":"in_progress"}]}"#
                .to_string(),
        },
        MockReply::Text("Planned.".to_string()),
    ])
    .await;
    h.submit("make a plan").await;

    let screen = h.render();
    assert!(screen.contains("write more tests"), "{screen}");
    assert!(!screen.contains("/goal active"), "{screen}");
}

/// A paused goal still gets a panel row — the session is holding it — but the
/// label says `paused`, not `active`.
#[tokio::test]
async fn a_paused_goal_shows_a_paused_row() {
    let mut h = Harness::new(vec![]).await;
    h.render();
    *h.app.goal.lock().unwrap() = Some(hrdr_agent::Goal {
        content: "on hold".to_string(),
        status: hrdr_agent::GoalStatus::Paused,
    });

    let screen = h.render();
    assert!(screen.contains("○ /goal paused"), "{screen}");
    assert!(!screen.contains("/goal active"), "{screen}");
    assert!(
        !screen.contains("on hold"),
        "the panel stays compact: {screen}"
    );
}

/// An idle tick compacts the main session while its prompt cache is still warm,
/// replaces the history with the summary, and reports through the turn channel.
#[tokio::test]
async fn an_idle_tick_compacts_while_the_prompt_cache_is_warm() {
    use std::time::{Duration, Instant};

    let mut h = Harness::new(vec![
        MockReply::Text("Summary of the conversation so far.".into()),
        MockReply::Text("ok".into()),
    ])
    .await;
    {
        let mut agent = h.app.agent.lock().await;
        let big = "x".repeat(120_000);
        for i in 0..3 {
            agent.push_user_note(format!("{big} turn {i}"));
        }
        agent.set_context_window(Some(100_000));
        agent.set_cache_expiry_for_test(
            Some(Duration::from_secs(300)),
            Some(Instant::now() - Duration::from_secs(250)),
            None,
        );
    }

    h.app.maybe_compact_expiring_cache();
    loop {
        let msg = h.rx.recv().await.expect("the compaction task reports");
        let done = matches!(msg, TurnMsg::CacheExpiryCompacted(_));
        h.app.on_turn_msg(msg);
        if done {
            break;
        }
    }

    let agent = h.app.agent.lock().await;
    assert!(
        agent
            .messages_owned()
            .iter()
            .any(|m| matches!(&m.origin, hrdr_agent::MessageOrigin::Summary(_))),
        "the idle compaction replaced the history with a summary"
    );
}

/// A `/compact` typed while the idle cache-warming compaction runs is queued
/// behind the pass and runs as soon as the pass ends, not after some later turn.
#[tokio::test]
async fn a_compact_typed_during_an_idle_cache_compaction_runs_when_it_ends() {
    use std::time::{Duration, Instant};

    let mut h = Harness::new(vec![
        MockReply::Text("Summary of the conversation so far.".into()),
        MockReply::Text("ok".into()),
    ])
    .await;
    {
        let mut agent = h.app.agent.lock().await;
        let big = "x".repeat(120_000);
        for i in 0..3 {
            agent.push_user_note(format!("{big} turn {i}"));
        }
        agent.set_context_window(Some(100_000));
        agent.set_cache_expiry_for_test(
            Some(Duration::from_secs(300)),
            Some(Instant::now() - Duration::from_secs(250)),
            None,
        );
    }

    h.app.maybe_compact_expiring_cache();
    assert!(h.app.running(), "the idle pass holds the agent");
    h.type_str("/compact");
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.queued_commands(),
        1,
        "the /compact waits for the pass"
    );

    h.wait_for("the idle compaction", |msg| {
        matches!(msg, TurnMsg::CacheExpiryCompacted(_))
    })
    .await;
    assert_eq!(h.app.queued_commands(), 0, "it left the queue");
    assert!(
        h.app.turn_handle_is_compaction && h.app.running(),
        "and runs as the pass ends"
    );
    h.wait_for("the /compact", |msg| matches!(msg, TurnMsg::Compacted(..)))
        .await;
    assert!(!h.app.running(), "nothing else was queued");
}

/// A message sent while the idle cache-warming compaction runs waits for the
/// pass, then opens the turn it was waiting for, instead of sitting queued
/// until the next input.
#[tokio::test]
async fn a_message_sent_during_an_idle_cache_compaction_opens_the_next_turn() {
    use std::time::{Duration, Instant};

    let mut h = Harness::new(vec![
        MockReply::Text("Summary of the conversation so far.".into()),
        MockReply::Text("ok".into()),
    ])
    .await;
    {
        let mut agent = h.app.agent.lock().await;
        let big = "x".repeat(120_000);
        for i in 0..3 {
            agent.push_user_note(format!("{big} turn {i}"));
        }
        agent.set_context_window(Some(100_000));
        agent.set_cache_expiry_for_test(
            Some(Duration::from_secs(300)),
            Some(Instant::now() - Duration::from_secs(250)),
            None,
        );
    }

    h.app.maybe_compact_expiring_cache();
    assert!(h.app.running(), "the idle pass holds the agent");
    h.type_str("sent mid-pass");
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.pending(),
        vec!["sent mid-pass".to_string()],
        "the message waits for the pass"
    );

    h.wait_for("the idle compaction", |msg| {
        matches!(msg, TurnMsg::CacheExpiryCompacted(_))
    })
    .await;
    assert!(
        h.app.running(),
        "the queued message opened a turn as the pass ended"
    );
    h.pump().await;

    assert!(h.app.pending().is_empty(), "nothing is left queued");
    let bodies = h._mock.bodies();
    assert_eq!(bodies.len(), 2, "the summary, then the turn");
    assert!(
        bodies[1].contains("sent mid-pass"),
        "the message reached the model"
    );
}

/// Bare `/goal` shows the goal in the popup and reaches no model.
#[tokio::test]
async fn slash_goal_opens_the_popup_and_sends_no_prompt() {
    let mut h = Harness::new(vec![]).await;
    // Render first: the pane adopts the agent's goal on the first sync.
    h.render();
    *h.app.goal.lock().unwrap() = Some(hrdr_agent::Goal::new("keep releases green".to_string()));

    h.submit("/goal").await;

    let popup = h.app.popup.as_ref().expect("the goal popup is open");
    assert_eq!(popup.text, "goal — pending\n\n○ keep releases green");
    assert_eq!(h._mock.request_count(), 0);

    // Reading again re-opens the popup with the goal as it is NOW, not the one
    // the first read froze. Dismiss first: an open popup swallows input.
    h.press(KeyCode::Esc);
    assert!(h.app.popup.is_none(), "Esc dismissed the popup");
    *h.app.goal.lock().unwrap() = Some(hrdr_agent::Goal::new("ship the docs".to_string()));
    h.submit("/goal").await;
    let popup = h.app.popup.as_ref().expect("the popup is open again");
    assert_eq!(
        popup.text, "goal — pending\n\n○ ship the docs",
        "the second read shows the current goal"
    );
    assert_eq!(h._mock.request_count(), 0);
}

/// `/goal pause`, `/goal resume` and `/goal clear` act on the goal from the
/// frontend, with no model turn, and say what they did — with a goal and
/// without one. A bare `/goal` with none says so.
#[tokio::test]
async fn slash_goal_pause_resume_and_clear_act_on_the_goal_without_a_turn() {
    let mut h = Harness::new(vec![]).await;
    h.render();
    let goal = h.app.goal.clone();
    let reply = async |h: &mut Harness, line: &str| {
        h.submit(line).await;
        h.app.toasts.last_body().unwrap_or_default().to_string()
    };

    assert_eq!(reply(&mut h, "/goal").await, "no goal");
    assert_eq!(reply(&mut h, "/goal pause").await, "no goal to pause");
    assert_eq!(reply(&mut h, "/goal resume").await, "no paused goal");
    assert_eq!(reply(&mut h, "/goal clear").await, "no goal to clear");
    assert_eq!(*goal.lock().unwrap(), None, "no word set a goal");

    *goal.lock().unwrap() = Some(hrdr_agent::Goal::new("keep releases green".to_string()));
    assert_eq!(reply(&mut h, "/goal pause").await, "goal paused");
    assert!(
        goal.lock()
            .unwrap()
            .as_ref()
            .is_some_and(hrdr_agent::Goal::is_paused)
    );
    assert_eq!(reply(&mut h, "/goal pause").await, "goal already paused");
    assert_eq!(reply(&mut h, "/goal resume").await, "goal resumed");
    assert!(
        goal.lock()
            .unwrap()
            .as_ref()
            .is_some_and(hrdr_agent::Goal::is_active)
    );
    assert_eq!(reply(&mut h, "/goal resume").await, "goal already active");
    assert_eq!(reply(&mut h, "/goal clear").await, "goal cleared");
    assert_eq!(*goal.lock().unwrap(), None);
    assert_eq!(h._mock.request_count(), 0, "none of them reached the model");
}

/// The words `/goal` acts on are reserved, whatever their case: `/goal pause`
/// with no goal set pauses nothing and does not become the goal "pause".
#[tokio::test]
async fn the_reserved_goal_words_are_not_goal_text() {
    let mut h = Harness::new(vec![]).await;
    h.render();
    for word in ["pause", "resume", "clear", "Pause"] {
        h.submit(&format!("/goal {word}")).await;
        assert_eq!(
            *h.app.goal.lock().unwrap(),
            None,
            "`/goal {word}` set no goal"
        );
    }
    assert_eq!(h._mock.request_count(), 0);
    assert!(user_entries(&h).is_empty(), "{:?}", user_entries(&h));
}

/// `/goal clear` runs while a turn holds the agent lock. Dispatch is synchronous
/// here on purpose: an implementation that awaited that lock could not have
/// changed the goal before the guard drops — it would have had to wait for the
/// turn instead. The frontend-local commands touch only the goal's own mutex.
#[tokio::test]
async fn slash_goal_clear_does_not_wait_on_the_agent_lock() {
    let mut h = Harness::new(vec![]).await;
    // Render first, so the pane's goal is the agent's own.
    h.render();
    *h.app.goal.lock().unwrap() = Some(hrdr_agent::Goal::new("keep releases green".to_string()));

    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.type_str("/goal clear");
    h.press(KeyCode::Enter);
    drop(guard);

    assert_eq!(*h.app.goal.lock().unwrap(), None);
    assert_eq!(h._mock.request_count(), 0);
}

#[tokio::test]
async fn parallel_tool_calls_in_one_turn_all_run() {
    // One turn requests two tools; the follow-up request ends with text.
    let mut h = Harness::new(vec![
        MockReply::ToolCalls(vec![
            (
                "todo_create".to_string(),
                r#"{"items":[{"content":"first task","status":"in_progress"}]}"#.to_string(),
            ),
            ("glob".to_string(), r#"{"pattern":"*"}"#.to_string()),
        ]),
        MockReply::Text("Both ran.".to_string()),
    ])
    .await;
    h.submit("do two things").await;
    // Both calls landed in the transcript. (Asserted there, not on the screen:
    // the tool blocks scroll off the top of a 30-row terminal.)
    let tools: Vec<String> = h
        .app
        .transcript()
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::Tool { name, .. } => Some(name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(tools, ["todo_create", "glob"], "both tools ran, in order");

    let screen = h.render();
    assert!(
        screen.contains("Both ran."),
        "final reply missing:\n{screen}"
    );
    assert!(!h.app.running());
}

#[tokio::test]
async fn read_only_tool_calls_run_concurrently_in_order() {
    // Two read-only calls in one turn exercise the concurrent batch path;
    // results must land (and render) for both, in call order.
    let mut h = Harness::new(vec![
        MockReply::ToolCalls(vec![
            ("glob".to_string(), r#"{"pattern":"*"}"#.to_string()),
            (
                "grep".to_string(),
                r#"{"pattern":"nothing-matches-this"}"#.to_string(),
            ),
        ]),
        MockReply::Text("Both read.".to_string()),
    ])
    .await;
    h.submit("scan the project").await;
    // Asserted on the transcript, not the screen — same reason as
    // `two_tool_calls_in_one_turn_both_run`: a tool block sits well above the
    // final reply, and anything that adds rows (a notice, a longer result)
    // scrolls it off the top of a 30-row terminal. What this test is about is
    // that both concurrent calls landed, in call order; the viewport is not the
    // place to ask.
    let tools: Vec<String> = h
        .app
        .transcript()
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::Tool { name, .. } => Some(name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        tools,
        ["glob", "grep"],
        "both read-only tools ran, in order"
    );
    // The final reply is the newest entry, so it IS reliably on screen.
    let screen = h.render();
    assert!(
        screen.contains("Both read."),
        "final reply missing:
{screen}"
    );
    assert!(!h.app.running());
}

#[tokio::test]
async fn step_budget_exhaustion_wraps_up_instead_of_failing() {
    // max_steps = 2: two tool rounds, then the harness must ask the model to
    // wrap up (a final no-tools round) instead of erroring the turn.
    let mut h = Harness::with_max_steps(
        vec![
            MockReply::ToolCalls(vec![("glob".to_string(), r#"{"pattern":"*"}"#.to_string())]),
            MockReply::ToolCalls(vec![("glob".to_string(), r#"{"pattern":"*"}"#.to_string())]),
            MockReply::Text("Ran out of budget; here's where things stand.".to_string()),
        ],
        2,
    )
    .await;
    h.submit("loop forever").await;
    let screen = h.render();
    assert!(
        screen.contains("here's where things stand."),
        "wrap-up text missing:
{screen}"
    );
    assert!(
        screen.contains("tool-round limit reached"),
        "notice missing:
{screen}"
    );
    assert!(!h.app.running());
}

#[tokio::test]
async fn verbatim_failing_retry_is_refused_on_third_attempt() {
    // The model retries the exact same failing call three rounds in a row;
    // the third must be refused without executing, then the turn ends.
    let bad = || {
        MockReply::ToolCalls(vec![(
            "read".to_string(),
            r#"{"path":"no/such/file.txt"}"#.to_string(),
        )])
    };
    let mut h = Harness::new(vec![
        bad(),
        bad(),
        bad(),
        MockReply::Text("Giving up differently.".to_string()),
    ])
    .await;
    h.submit("read that file").await;
    // The three identical reads group behind a summary header; expand the
    // groups so the assertion can see their results.
    h.app.verbose = true;
    let screen = h.render();
    assert!(
        screen.contains("failed 2 times in a row"),
        "nudge missing:
{screen}"
    );
    assert!(
        screen.contains("refused without running"),
        "refusal missing:
{screen}"
    );
    assert!(
        screen.contains("Giving up differently."),
        "final text missing:
{screen}"
    );
    assert!(!h.app.running());
}

#[tokio::test]
async fn a_failing_tool_call_is_surfaced_but_not_fatal() {
    // The model hallucinates a tool that doesn't exist; the turn must recover.
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "nonexistent_tool".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("Recovered fine.".to_string()),
    ])
    .await;
    h.submit("use a bad tool").await;
    // The lone tool call collapses behind its summary; fan it out so the
    // result — where the error lives — renders.
    h.app.verbose = true;
    let screen = h.render();
    // The error is shown to the user (and was fed back to the model)…
    assert!(
        screen.contains("unknown tool") || screen.contains("Error"),
        "tool error not surfaced:\n{screen}"
    );
    // …and the turn continued to a normal reply instead of dying.
    assert!(
        screen.contains("Recovered fine."),
        "did not recover after tool error:\n{screen}"
    );
    assert!(!h.app.running());
}

#[tokio::test]
async fn clear_wipes_the_transcript() {
    let mut h = Harness::new(vec![MockReply::Text("first answer".to_string())]).await;
    h.submit("remember this").await;
    assert!(h.render().contains("first answer"));

    // `/clear` resets to a fresh session — prior turns must be gone.
    h.submit("/clear").await;
    let screen = h.render();
    assert!(
        screen.contains("conversation cleared"),
        "clear notice missing:\n{screen}"
    );
    assert!(
        !screen.contains("first answer") && !screen.contains("remember this"),
        "old transcript survived /clear:\n{screen}"
    );
    assert!(!h.app.running());
}

#[tokio::test]
async fn slash_help_renders_locally_without_a_turn() {
    let mut h = Harness::new(vec![]).await;
    // `/help` is handled locally — no model turn, so nothing is consumed.
    h.submit("/help").await;
    let popup = h.app.popup.as_ref().expect("the help popup is open");
    assert!(
        popup.text.contains("/exit") && popup.text.contains("reload AGENTS.md"),
        "help output missing from the popup"
    );
    // The popup renders its top — the command list — and Esc closes it.
    let screen = h.render();
    assert!(screen.contains("/new"), "the help popup renders:\n{screen}");
    h.press(KeyCode::Esc);
    assert!(h.app.popup.is_none(), "Esc closes the help popup");
    assert!(!h.app.running());
}

#[tokio::test]
async fn usage_captured_after_turn() {
    // The mock always sends prompt_tokens:10 completion_tokens:5 in its usage chunk.
    let mut h = Harness::new(vec![MockReply::Text("pong".to_string())]).await;
    assert!(
        h.app.state().usage.last().is_none(),
        "last_usage must be None before any turn"
    );
    h.submit("ping").await;
    assert!(!h.app.running());
    assert_eq!(
        h.app.state().usage.last(),
        Some((10, 5)),
        "last_usage should be populated from the mock's usage SSE chunk"
    );
}

#[tokio::test]
async fn multi_chunk_text_assembles_correctly() {
    // Three separate SSE content frames should be concatenated into one Assistant entry.
    let mut h = Harness::new(vec![MockReply::MultiChunk(vec![
        "Hel".to_string(),
        "lo, ".to_string(),
        "world!".to_string(),
    ])])
    .await;
    h.submit("say hello").await;
    assert!(!h.app.running());
    // The accumulator must stitch the deltas into a single entry.
    let assembled = h.app.transcript().iter().find_map(|e| match &e.kind {
        EntryKind::Assistant(s) => Some(s.clone()),
        _ => None,
    });
    assert_eq!(
        assembled.as_deref(),
        Some("Hello, world!"),
        "streamed chunks not assembled correctly: {assembled:?}"
    );
}

#[tokio::test]
async fn reasoning_entry_appended_to_transcript() {
    // A reasoning_content SSE delta lands as EntryKind::Reasoning alongside the
    // normal EntryKind::Assistant — stored regardless of `thinking` (the toggle
    // only gates rendering, see the render test below).
    let mut h = Harness::new(vec![MockReply::TextWithReasoning {
        reasoning: "I am thinking.".to_string(),
        text: "Done.".to_string(),
    }])
    .await;
    h.submit("think").await;
    assert!(!h.app.running());
    let has_reasoning = h.app.transcript().iter().any(
        |e| matches!(&e.kind, EntryKind::Reasoning { text, .. } if text.contains("I am thinking.")),
    );
    assert!(
        has_reasoning,
        "EntryKind::Reasoning missing from transcript"
    );
    let has_text = h
        .app
        .transcript()
        .iter()
        .any(|e| matches!(&e.kind, EntryKind::Assistant(t) if t.as_str() == "Done."));
    assert!(has_text, "EntryKind::Assistant missing from transcript");
}

/// The unified input path folds the `Steered` event into a SINGLE user entry —
/// it does not `push_entry(Entry::user)` one itself. Guards BOTH regressions at
/// once: a dropped push (0 entries) and a double one (push + fold = 2 entries).
#[tokio::test]
async fn a_submitted_message_appears_as_exactly_one_user_entry() {
    let mut h = Harness::new(vec![MockReply::Text("ack".into())]).await;
    h.submit("wire up the parser").await;

    let user_entries = h
        .app
        .transcript()
        .iter()
        .filter(|e| matches!(&e.kind, EntryKind::User(t) if t == "wire up the parser"))
        .count();
    assert_eq!(
        user_entries, 1,
        "exactly one user entry — not zero (dropped) and not two (double-pushed)"
    );
}

/// `/init` runs a HIDDEN turn via `launch_hidden`: the init prompt is pushed
/// into the model's history as a note, not shown as something the user typed.
/// The opener-less turn path deliberately emits no `Steered`, so no visible user
/// entry is folded in — yet the turn still runs and the model replies.
#[tokio::test]
async fn init_runs_a_hidden_turn_without_a_visible_user_entry() {
    let mut h = Harness::new(vec![MockReply::Text("wrote AGENTS.md".into())]).await;
    h.submit("/init").await;
    assert!(!h.app.running(), "the hidden turn settled");

    // No user entry at all: neither the `/init` command nor the hidden init
    // prompt appears as something the user said.
    let user_entries = h
        .app
        .transcript()
        .iter()
        .filter(|e| matches!(&e.kind, EntryKind::User(_)))
        .count();
    assert_eq!(
        user_entries, 0,
        "the hidden init prompt is never shown as a user entry"
    );

    // But a turn DID run against it: the model's reply is in the transcript.
    let replied = h
        .app
        .transcript()
        .iter()
        .any(|e| matches!(&e.kind, EntryKind::Assistant(t) if t.contains("wrote AGENTS.md")));
    assert!(replied, "the hidden turn ran and the model replied");
}

#[tokio::test]
async fn reasoning_hidden_shows_a_summary_until_thinking() {
    // Reasoning is hidden by default: the thought is stored as
    // EntryKind::Reasoning but renders as a folded summary line — never the raw
    // text — until /thinking on shows it.
    let mut h = Harness::new(vec![MockReply::TextWithReasoning {
        reasoning: "secret thought".to_string(),
        text: "visible reply".to_string(),
    }])
    .await;
    assert!(!h.app.thinking, "thinking must default to false");
    assert!(!h.app.verbose, "verbose must default to false");
    h.submit("think aloud").await;
    assert!(!h.app.running());
    let screen = h.render();
    assert!(
        !screen.contains("secret thought"),
        "reasoning leaked into render when disabled:\n{screen}"
    );
    assert!(
        screen.contains("Thought for"),
        "the hidden thought leaves a summary entry:\n{screen}"
    );
    assert!(
        screen.contains("visible reply"),
        "text reply missing from render:\n{screen}"
    );
    // /thinking on shows the thinking in full without turning verbose on.
    h.submit("/thinking on").await;
    assert!(h.app.thinking, "/thinking on shows reasoning");
    assert!(!h.app.verbose, "/thinking on leaves verbose off");
    let screen = h.render();
    assert!(
        screen.contains("secret thought"),
        "/thinking on must render the thinking:\n{screen}"
    );
    // /thinking off folds it back behind the summary.
    h.submit("/thinking off").await;
    assert!(!h.app.thinking, "/thinking off hides reasoning");
    assert!(
        !h.render().contains("secret thought"),
        "reasoning leaked after /thinking off"
    );
}

/// A slash command's status line (`/verbose off`) is a toast, not a
/// transcript entry: it never touches the streaming thinking block, so the
/// thought stays one block and closes normally when the reply arrives — no
/// split into two running halves around a notice.
#[tokio::test]
async fn a_slash_commands_status_toasts_instead_of_entering_the_transcript() {
    let mut h = Harness::new(vec![]).await;
    use hrdr_agent::AgentEvent;

    // A turn is in flight, streaming a thought.
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.inject(AgentEvent::Reasoning("secret thought".into()));
    assert!(
        h.app
            .transcript()
            .last()
            .is_some_and(|e| matches!(&e.kind, EntryKind::Reasoning { took_ms: None, .. })),
        "the thought is open and streaming"
    );

    // `/verbose off` mid-thought: its "verbose mode off" line goes to the
    // toast stack — the transcript is untouched.
    h.type_str("/verbose off");
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.toasts.last_body(),
        Some("verbose mode off"),
        "the status line toasts"
    );
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Notice(s) if s == "verbose mode off")),
        "the status line did not enter the transcript:\n{:?}",
        h.app.transcript()
    );

    // The reply closes the thought normally — one block, never split.
    h.inject(AgentEvent::Text("visible reply".into()));
    h.app
        .registry
        .update(hrdr_agent::MAIN_KEY, |e| e.running = false);
    let t = h.app.transcript();
    let thoughts: Vec<&Entry> = t
        .iter()
        .filter(|e| matches!(e.kind, EntryKind::Reasoning { .. }))
        .collect();
    assert_eq!(
        thoughts.len(),
        1,
        "the thought is one block, never split:\n{t:?}"
    );
    assert!(
        matches!(
            &thoughts[0].kind,
            EntryKind::Reasoning {
                took_ms: Some(_),
                ..
            }
        ),
        "the thought closed instead of staying running: {:?}",
        thoughts[0].kind
    );
}

/// A slash command's data output (`/cost`) renders in an Esc-dismissible
/// popup instead of the transcript, and Esc closes it.
#[tokio::test]
async fn a_data_commands_output_shows_in_an_esc_dismissible_popup() {
    let mut h = Harness::new(vec![]).await;

    // `/cost` posts its line synchronously (no spawned task).
    h.type_str("/cost");
    h.press(KeyCode::Enter);
    let popup = h.app.popup.as_ref().expect("the cost popup is open");
    assert!(
        popup.text.contains("tokens: ↑"),
        "the cost data is in the popup: {:?}",
        popup.text
    );
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Notice(s) if s.contains("tokens: ↑"))),
        "the cost output did not enter the transcript:\n{:?}",
        h.app.transcript()
    );

    // It renders.
    let screen = h.render();
    assert!(screen.contains("tokens: ↑"), "the popup renders:\n{screen}");

    // Esc dismisses it.
    h.press(KeyCode::Esc);
    assert!(h.app.popup.is_none(), "Esc closes the popup");
}

/// A spawned data command (`/status`) posts its output through the async line
/// channel and lands in the same Esc-dismissible popup.
#[tokio::test]
async fn an_async_data_commands_output_lands_in_the_popup() {
    let mut h = Harness::new(vec![]).await;

    h.type_str("/status");
    h.press(KeyCode::Enter);
    // The `/status` body is built in a spawned task; drain until it lands.
    loop {
        let msg = h.rx.recv().await.expect("the status line arrives");
        h.app.on_turn_msg(msg);
        if h.app.popup.is_some() {
            break;
        }
    }
    let popup = h.app.popup.as_ref().expect("the status popup is open");
    assert!(
        popup.text.contains("session:") && popup.text.contains("model:"),
        "the status data is in the popup: {:?}",
        popup.text
    );

    h.press(KeyCode::Esc);
    assert!(h.app.popup.is_none(), "Esc closes the popup");
}

/// `/verbose` is a strict on/off toggle — the rename of `/expand`. A bare
/// `/verbose` flips the mode, `on`/`off` set it. On fans every tool GROUP out
/// in full; off folds them all back behind their summaries.
#[tokio::test]
async fn verbose_toggles_all_tool_blocks_between_on_and_off() {
    let mut h = Harness::new(vec![]).await;
    let t = |secs: i64| hrdr_app::time_from_unix(secs, jiff::Timestamp::now());
    // Two finished calls: a group of two, folded behind its summary by default.
    // The result text appears in no collapsed form, so its presence is proof
    // the calls rendered in full.
    h.app.transcript_mut().push(Entry::at(
        EntryKind::Tool {
            id: "c1".into(),
            name: "shell".into(),
            args: r#"{"command":"echo hi"}"#.into(),
            result: "VERBOSE-MODE-RESULT".into(),
            ok: true,
            done: true,
        },
        t(1_700_000_000),
    ));
    h.app.transcript_mut().push(Entry::at(
        EntryKind::Tool {
            id: "c2".into(),
            name: "read".into(),
            args: r#"{"path":"x"}"#.into(),
            result: "SECOND-RESULT".into(),
            ok: true,
            done: true,
        },
        t(1_700_000_001),
    ));
    assert!(!h.app.verbose, "default is folded behind the summary");
    assert!(
        !h.render().contains("VERBOSE-MODE-RESULT"),
        "folded by default"
    );

    // Bare `/verbose` toggles on: the collapsed block renders in full.
    h.submit("/verbose").await;
    assert!(h.app.verbose, "a bare /verbose turns the mode on");
    assert!(
        h.render().contains("VERBOSE-MODE-RESULT"),
        "on shows every tool's full output"
    );

    // `/verbose off` collapses everything and returns to manual mode.
    h.submit("/verbose off").await;
    assert!(!h.app.verbose, "/verbose off turns the mode off");
    assert!(
        !h.render().contains("VERBOSE-MODE-RESULT"),
        "off collapses again"
    );

    // The explicit setter, then the flip back off.
    h.submit("/verbose on").await;
    assert!(h.app.verbose, "/verbose on sets the mode on");
    h.submit("/verbose").await;
    assert!(!h.app.verbose, "a bare /verbose flips back off");
    assert!(!h.app.thinking, "/verbose does not touch thinking");
}

#[tokio::test]
async fn thinking_and_verbose_toggles_are_independent() {
    let mut h = Harness::new(vec![]).await;
    let t = |secs: i64| hrdr_app::time_from_unix(secs, jiff::Timestamp::now());
    h.app.transcript_mut().push(Entry::at(
        EntryKind::Reasoning {
            text: "THINKING-ONLY-THOUGHT".into(),
            took_ms: Some(1_200),
        },
        t(1_700_000_000),
    ));
    let reasoning_id = h.app.transcript().last().unwrap().id();
    h.app.transcript_mut().push(Entry::at(
        EntryKind::Tool {
            id: "c1".into(),
            name: "shell".into(),
            args: r#"{"command":"echo hi"}"#.into(),
            result: "VERBOSE-ONLY-OUTPUT".into(),
            ok: true,
            done: true,
        },
        t(1_700_000_001),
    ));

    // Default: both folded.
    let screen = h.render();
    assert!(
        !screen.contains("THINKING-ONLY-THOUGHT"),
        "reasoning starts folded:\n{screen}"
    );
    assert!(
        !screen.contains("VERBOSE-ONLY-OUTPUT"),
        "tool output starts folded:\n{screen}"
    );

    // `/thinking` (bare toggle) turns thinking on and repaints immediately
    // while keeping tool output compact.
    h.submit("/thinking").await;
    assert!(h.app.thinking);
    assert!(!h.app.verbose);
    let screen = h.render();
    assert!(
        screen.contains("THINKING-ONLY-THOUGHT"),
        "thinking=true renders reasoning in full:\n{screen}"
    );
    assert!(
        !screen.contains("VERBOSE-ONLY-OUTPUT"),
        "thinking=true must not expand tool output:\n{screen}"
    );

    // Bare `/thinking` toggles back off and repaints immediately.
    h.submit("/thinking").await;
    assert!(!h.app.thinking);
    let screen = h.render();
    assert!(
        !screen.contains("THINKING-ONLY-THOUGHT"),
        "toggling /thinking off repaints reasoning collapsed:\n{screen}"
    );

    // `/verbose on` expands tool output while keeping reasoning collapsed.
    h.submit("/verbose on").await;
    assert!(h.app.verbose);
    assert!(!h.app.thinking);
    let screen = h.render();
    assert!(
        screen.contains("VERBOSE-ONLY-OUTPUT"),
        "verbose=true expands tool output:\n{screen}"
    );
    assert!(
        !screen.contains("THINKING-ONLY-THOUGHT"),
        "verbose=true must not expand reasoning:\n{screen}"
    );

    // Individually opening a reasoning block still works while verbose=true,
    // and `/verbose off` does not close it.
    h.app.open_entries.insert(reasoning_id);
    let screen = h.render();
    assert!(
        screen.contains("THINKING-ONLY-THOUGHT") && screen.contains("VERBOSE-ONLY-OUTPUT"),
        "individually opened reasoning renders alongside expanded tool:\n{screen}"
    );
    h.submit("/verbose off").await;
    let screen = h.render();
    assert!(
        !screen.contains("VERBOSE-ONLY-OUTPUT"),
        "/verbose off collapses tool output:\n{screen}"
    );
    assert!(
        screen.contains("THINKING-ONLY-THOUGHT"),
        "/verbose off leaves individually opened reasoning open:\n{screen}"
    );

    // `/thinking off` clears individually opened reasoning blocks too.
    h.submit("/thinking off").await;
    let screen = h.render();
    assert!(
        !screen.contains("THINKING-ONLY-THOUGHT"),
        "/thinking off folds individually opened reasoning:\n{screen}"
    );
}

#[tokio::test]
async fn statusbar_slash_command_updates_state() {
    let _data_home = isolated_data_home();
    // /statusbar is a local slash command — no model turn consumed.
    let mut h = Harness::new(vec![]).await;
    assert!(
        h.app.statusbar_mode == StatusBarMode::Truncate,
        "statusbar_mode should default to Truncate"
    );
    h.submit("/statusbar none").await;
    assert!(
        h.app.statusbar_mode == StatusBarMode::None,
        "/statusbar none did not set None mode"
    );
    h.submit("/statusbar wrap").await;
    assert!(
        h.app.statusbar_mode == StatusBarMode::Wrap,
        "/statusbar wrap did not set Wrap mode"
    );
    h.submit("/statusbar truncate").await;
    assert!(
        h.app.statusbar_mode == StatusBarMode::Truncate,
        "/statusbar truncate did not set Truncate mode"
    );
    assert!(!h.app.running());
}

// ---------------------------------------------------------------------------
// Scroll-offset preservation (Task 27 regression guard)
// ---------------------------------------------------------------------------

/// `TurnMsg::System` (async out-of-band line, e.g. a late `/models` result)
/// must NOT reset `scroll_offset` when the user has scrolled up.  When already
/// following (offset == 0) the value must remain 0 (still following).
#[tokio::test]
async fn system_msg_preserves_scroll_when_scrolled_up() {
    let mut h = Harness::new(vec![]).await;

    // Simulate the user having scrolled up.
    h.app.scroll_offset = 10;
    h.app
        .on_turn_msg(TurnMsg::System("async /models result".to_string()));
    assert_eq!(
        h.app.scroll_offset, 10,
        "TurnMsg::System reset scroll_offset while user was scrolled up"
    );

    // While following (offset == 0) the value must stay 0.
    h.app.scroll_offset = 0;
    h.app
        .on_turn_msg(TurnMsg::System("another notice".to_string()));
    assert_eq!(
        h.app.scroll_offset, 0,
        "TurnMsg::System changed scroll_offset while user was following"
    );
}

/// `TurnMsg::Diff` (async diff block from `/diff`) must not yank the scroll
/// position when the user is scrolled up.
#[tokio::test]
async fn diff_msg_preserves_scroll_when_scrolled_up() {
    let mut h = Harness::new(vec![]).await;

    h.app.scroll_offset = 5;
    h.app.on_turn_msg(TurnMsg::Diff(
        "--- a\n+++ b\n@@ -1 +1 @@\n-old\n+new".to_string(),
    ));
    assert_eq!(
        h.app.scroll_offset, 5,
        "TurnMsg::Diff reset scroll_offset while user was scrolled up"
    );

    h.app.scroll_offset = 0;
    h.app.on_turn_msg(TurnMsg::Diff(
        "--- a\n+++ b\n@@ -1 +1 @@\n-old\n+new".to_string(),
    ));
    assert_eq!(
        h.app.scroll_offset, 0,
        "TurnMsg::Diff changed scroll_offset while user was following"
    );
}

/// `AgentEvent::Notice` (MCP warning, health alert, step-budget exhaustion,
/// etc.) must not reset the scroll position when the user is scrolled up.
#[tokio::test]
async fn notice_event_preserves_scroll_when_scrolled_up() {
    use hrdr_agent::AgentEvent;

    let mut h = Harness::new(vec![]).await;

    h.app.scroll_offset = 7;
    h.inject(AgentEvent::Notice("tool-round limit reached".to_string()));
    assert_eq!(
        h.app.scroll_offset, 7,
        "AgentEvent::Notice reset scroll_offset while user was scrolled up"
    );

    h.app.scroll_offset = 0;
    h.inject(AgentEvent::Notice("health warning".to_string()));
    assert_eq!(
        h.app.scroll_offset, 0,
        "AgentEvent::Notice changed scroll_offset while user was following"
    );
}

// ---------------------------------------------------------------------------
// Transcript scroll clamp (render-driven)
// ---------------------------------------------------------------------------

/// After a render pass, `scroll_offset` must be clamped to `max_scroll` (the
/// actual content height minus the viewport height).  Setting an absurdly large
/// offset and then rendering must bring it back in range.
#[tokio::test]
async fn scroll_offset_clamped_to_max_scroll_after_render() {
    let mut h = Harness::new(vec![MockReply::Text("hello world".to_string())]).await;
    h.submit("hi").await;
    // An unreachably large scroll offset.
    h.app.scroll_offset = usize::MAX / 2;
    h.render(); // drives draw(), which clamps scroll_offset to max_scroll
    assert!(
        h.app.scroll_offset <= h.app.max_scroll,
        "scroll_offset {} exceeds max_scroll {} after render",
        h.app.scroll_offset,
        h.app.max_scroll
    );
}

/// The rendered scrollback is a stack of blocks: the user prompt sits on its own
/// background, padded one column left/right and one blank row top/bottom, and a
/// tool call renders its name with a status mark plus the tool-specific detail.
///
/// Regression: this catches the padding, background, and separator regressions
/// that unit tests on `render_block` alone can't — it asserts on the actual
/// terminal cells, backgrounds included.
#[tokio::test]
async fn transcript_renders_padded_blocks_with_per_kind_backgrounds() {
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "shell".into(),
            args: r#"{"command":"echo hi"}"#.into(),
        },
        MockReply::Text("done".into()),
    ])
    .await;
    h.submit("run it").await;
    // The lone tool call collapses behind its summary; fan it out so its box —
    // the surface these assertions check — renders.
    h.app.verbose = true;

    let mut term = Terminal::new(TestBackend::new(60, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let theme = &h.app.theme;

    // Columns 0..59 — the last column is the scrollbar track, not block content.
    let row_text = |y: u16| -> String {
        (0..59)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let bg_at = |x: u16, y: u16| buf.cell(Position::new(x, y)).unwrap().bg;
    let find_row = |needle: &str| (0..40).find(|&y| row_text(y).contains(needle));

    // Content is inset by the block's horizontal padding, on both sides.
    let pad = " ".repeat(crate::ui::BLOCK_PAD_X);
    let user_y = find_row("run it").expect("user prompt rendered");
    // Padded one column in, on the user background, filled to the block's width.
    assert!(
        row_text(user_y).starts_with(&format!(
            "{}{}run it",
            crate::ui::BORDER_BAR,
            " ".repeat(crate::ui::BLOCK_PAD_X - 1)
        )),
        "the bar, then the remaining padding"
    );
    for x in 0..59 {
        assert_eq!(bg_at(x, user_y), theme.user_bg, "user row bg at x={x}");
    }
    // Blank padded rows above and below the text close the block.
    assert_eq!(bg_at(0, user_y - 1), theme.user_bg, "top pad row");
    assert_eq!(bg_at(0, user_y + 1), theme.user_bg, "bottom pad row");
    assert_eq!(
        without_bar(&row_text(user_y - 1)),
        "",
        "top pad row is blank"
    );
    assert_eq!(
        without_bar(&row_text(user_y + 1)),
        "",
        "bottom pad row is blank"
    );

    // A blank separator row (terminal bg) sits between blocks.
    assert_ne!(bg_at(0, user_y + 2), theme.user_bg, "separator row");

    // The tool box: status mark + name on the header, command below it, on the
    // tool background — flush with the transcript's own content column, like
    // every other block.
    let tool_y = find_row("✓ shell").expect("tool header rendered");
    assert_eq!(
        bg_at(0, tool_y),
        theme.user_bg,
        "the call's box carries the tool background"
    );
    assert_eq!(
        bg_at(2, tool_y),
        theme.user_bg,
        "the box itself shares the prompt bg"
    );
    assert!(
        row_text(tool_y + 1).starts_with(&format!("{pad}echo hi")),
        "command line"
    );
    assert!(
        find_row("hi").is_some(),
        "command output rendered:\n{}",
        buffer_to_string(buf)
    );
}

/// Resuming a session restores the whole transcript verbatim: every entry kind,
/// in order, each with its original timestamp.
///
/// Regression: rebuilding the display from the chat `messages` dropped the
/// model's thoughts, system notices, the per-turn stats line, and `/diff`
/// output — and stamped whatever survived with the current time.
#[tokio::test]
async fn resume_restores_the_full_transcript_with_its_timestamps() {
    let mut h = Harness::new(vec![]).await;

    let t = |secs: i64| hrdr_app::time_from_unix(secs, jiff::Timestamp::now());
    let transcript = vec![
        Entry::at(EntryKind::User("hi".into()), t(1_700_000_000)),
        Entry::at(
            EntryKind::Reasoning {
                text: "thinking".into(),
                took_ms: Some(1_200),
            },
            t(1_700_000_001),
        ),
        Entry::at(EntryKind::Assistant("hello".into()), t(1_700_000_002)),
        Entry::at(
            EntryKind::Tool {
                id: "c1".into(),
                name: "shell".into(),
                args: r#"{"command":"echo hi"}"#.into(),
                result: "hi".into(),
                ok: true,
                done: true,
            },
            t(1_700_000_003),
        ),
        Entry::at(EntryKind::Stats("✓ 59 tok".into()), t(1_700_000_004)),
        Entry::at(EntryKind::Diff("+added".into()), t(1_700_000_005)),
    ];
    let state = hrdr_app::SessionState {
        name: "old chat".into(),
        model: "local://test-model".parse().unwrap(),
        base_url: h.app.state().base_url.clone(),
        cwd: h.app.current_cwd(),
        messages: vec![hrdr_agent::Message::system("sys")],
        transcript: transcript.clone(),
        ..Default::default()
    };

    h.app
        .apply_session("old-chat".to_string(), hrdr_app::Session::new(state));

    // The restored entries are the saved ones, verbatim — kinds, order, times.
    // (Entries after these are the `/resume` notices, stamped now.)
    assert_eq!(&h.app.transcript()[..transcript.len()], &transcript[..]);
}

/// A tool call still running when the session was saved restores as finished
/// and failed — nothing can complete it now, and a `done: false` block would
/// spin forever on a restored transcript.
#[tokio::test]
async fn resume_settles_a_tool_call_that_was_still_running() {
    let mut h = Harness::new(vec![]).await;
    let state = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        messages: vec![hrdr_agent::Message::system("sys")],
        transcript: vec![Entry::tool_running("c1", "shell", "{}")],
        ..Default::default()
    };
    h.app
        .apply_session("interrupted".to_string(), hrdr_app::Session::new(state));

    let EntryKind::Tool { ok, done, .. } = &h.app.transcript()[0].kind else {
        panic!("tool entry lost");
    };
    assert!(*done, "no spinner on a restored block");
    assert!(!*ok);
}

/// A thought still streaming when the session was saved restores settled, for
/// the same reason a running tool call does: nothing can close it now, so its
/// summary would animate forever — and it would animate off the *fold* time,
/// counting `Thinking for …` up from the moment of the resume.
#[tokio::test]
async fn resume_settles_a_thought_that_was_still_streaming() {
    let mut h = Harness::new(vec![]).await;
    let state = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        messages: vec![hrdr_agent::Message::system("sys")],
        transcript: vec![Entry::now(EntryKind::Reasoning {
            text: "an interrupted thought".into(),
            took_ms: None,
        })],
        ..Default::default()
    };
    h.app
        .apply_session("interrupted".to_string(), hrdr_app::Session::new(state));

    let EntryKind::Reasoning { took_ms, .. } = &h.app.transcript()[0].kind else {
        panic!("reasoning entry lost");
    };
    assert_eq!(*took_ms, Some(0), "settled with the placeholder duration");
    let screen = h.render();
    assert!(
        screen.contains("Thought for"),
        "the restored summary reads settled:\n{screen}"
    );
    assert!(
        !screen.contains("Thinking for"),
        "never the live loader, which would tick forever:\n{screen}"
    );
}

/// Cancelling a turn settles a thought left open at the tail, exactly as it
/// settles a tool call left mid-run: only the *next* event closes a reasoning
/// block, and after a cancel no next event is coming.
///
/// And it settles it with the duration the block actually ran. The entries here
/// are the live ones the stream built, so their timestamps are real open times —
/// stamping the restored path's placeholder instead would put `Thought for 0s`
/// on a thought that ran twelve seconds, which is the reason the measurement
/// lives in the reducer at all.
#[tokio::test]
async fn cancelling_settles_a_thought_left_streaming() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    // Opened twelve seconds ago, so a real elapsed is distinguishable from the
    // placeholder zero.
    let opened = jiff::Timestamp::now() - jiff::SignedDuration::from_secs(12);
    h.app.push_entry(Entry::at(
        EntryKind::Reasoning {
            text: "a half-finished thought".into(),
            took_ms: None,
        },
        opened,
    ));
    let screen = h.render();
    assert!(
        screen.contains("Thinking for"),
        "it animates while the turn is in flight:\n{screen}"
    );

    h.app.cancel_turn();

    let took = h.app.transcript().iter().find_map(|e| match &e.kind {
        EntryKind::Reasoning { took_ms, .. } => Some(*took_ms),
        _ => None,
    });
    let took = took.expect("the thought survives the cancel");
    let took = took.expect("the cancelled thought is settled");
    assert!(
        took >= 12_000,
        "settled with the elapsed it really ran, not the restore path's \
         placeholder: {took}ms"
    );
    let screen = h.render();
    assert!(
        screen.contains("Thought for"),
        "the summary reads settled after the cancel:\n{screen}"
    );
    assert!(
        !screen.contains("Thought for 0s"),
        "and not as an instant thought:\n{screen}"
    );
    assert!(
        !screen.contains("Thinking for"),
        "the loader is gone for good:\n{screen}"
    );
}

/// An auto-save persists the state the app is already holding — every entry the
/// user saw, not just the ones reconstructible from the chat messages.
#[tokio::test]
async fn autosave_persists_every_transcript_entry() {
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "shell".into(),
            args: r#"{"command":"echo hi"}"#.into(),
        },
        MockReply::Text("all done".into()),
    ])
    .await;
    h.submit("run it").await;

    // The turn's stats line and the tool call are both in the state that a save
    // writes verbatim.
    let kinds = &h.app.transcript();
    assert!(
        kinds.iter().any(|e| matches!(e.kind, EntryKind::Stats(_))),
        "the per-turn stats line is part of the state"
    );
    assert!(
        kinds
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Tool { name, .. } if name == "shell")),
        "the tool call is part of the state"
    );
    assert!(
        h.app.state().is_saveable(),
        "a user message makes it saveable"
    );
}

/// Slash-command output renders like assistant output — markdown, undimmed
/// colors — on its own distinct background, so it reads as content rather than
/// chrome. Also pins the per-kind backgrounds against each other.
#[tokio::test]
async fn slash_command_output_renders_as_markdown_on_the_command_background() {
    let mut h = Harness::new(vec![]).await;
    // `/sessions` output is a plain system entry; markdown structure and bold
    // spans both survive the render.
    h.app.push_entry(Entry::system("**bold** output"));

    let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let theme = &h.app.theme;

    let row_text = |y: u16| -> String {
        (0..59)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let y = (0..20)
        .find(|&y| row_text(y).contains("bold output"))
        .expect("system entry rendered");

    let cell = buf.cell(Position::new(2, y)).unwrap();
    assert_eq!(cell.bg, theme.command_bg, "own background");
    assert_ne!(
        theme.command_bg, theme.user_bg,
        "distinct from user prompts (and so from tool blocks, which share it)"
    );
    // Markdown was parsed: the `**` markers are gone and the text is bold.
    assert!(
        !row_text(y).contains('*'),
        "markdown rendered: {:?}",
        row_text(y)
    );
    assert!(
        cell.modifier.contains(ratatui::style::Modifier::BOLD),
        "bold span survives"
    );
    // Not dimmed: system text uses the assistant's own color.
    assert_eq!(cell.fg, theme.assistant, "undimmed, like assistant output");
}

/// Nothing in the scrollback paints outside a block: every non-empty row starts
/// with the block's one-column left padding. The only bare rows are the blank
/// separators between blocks.
///
/// A message submitted while a turn runs is never injected mid-stream. When the
/// model ends the turn by answering — no tool call to ride in on — the message
/// waits and is sent as a turn of its own.
///
/// Regression: the text was pushed straight into the transcript at submit time
/// and the agent continued the finished turn to deliver it.
#[tokio::test]
async fn a_mid_turn_submit_waits_when_the_model_just_answers() {
    let mut h = Harness::new(vec![MockReply::Text("first reply".into())]).await;

    // A turn is in flight.
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("second question");
    h.press(KeyCode::Enter);

    assert_eq!(
        h.app.pending(),
        ["second question"],
        "the message is queued"
    );
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t == "second question")),
        "and not yet in the conversation"
    );
    assert!(h.app.running(), "the running turn was not disturbed");
    assert_eq!(h.app.editor.content(), "", "the draft was taken");

    // The turn ends: the queued message becomes a turn of its own.
    h.app.on_turn_msg(TurnMsg::Done(None));
    assert!(
        h.app.running(),
        "a fresh turn was spawned for the queued message"
    );
    // Its opener is drained and shown by `run` — via the folded `Steered` event,
    // not a push at submit time — so pump the relaunched turn to completion.
    h.pump().await;
    assert!(h.app.pending().is_empty(), "the queue drained");
    assert!(
        h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t == "second question")),
        "the queued message was sent after the turn"
    );
}

/// The steering path: a message queued while the model is working rides in with
/// the next round's tool results, so the model reads its tool output and the
/// correction together and can change course. It enters the transcript at
/// delivery — not at submit — so display order matches the model's view.
#[tokio::test]
async fn a_queued_message_rides_in_with_the_tool_results() {
    use hrdr_agent::AgentEvent;

    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);

    // Submitted while the model works.
    h.type_str("actually, use ripgrep");
    h.press(KeyCode::Enter);
    let user_entries = |h: &Harness| -> Vec<String> {
        h.app
            .transcript()
            .iter()
            .filter_map(|e| match &e.kind {
                EntryKind::User(t) => Some(t.clone()),
                _ => None,
            })
            .collect()
    };
    assert!(
        user_entries(&h).is_empty(),
        "not in the conversation until the model sees it"
    );
    // It is handed to the running turn, which drains it before its next request.
    assert_eq!(h.app.steering_len_for_test(), 1);
    assert_eq!(h.app.pending().len(), 1, "and shown as pending meanwhile");

    // `Agent::run` drains it after the round's tool results and says so — the queue
    // is the agent's, so taking it off is part of what the agent does, not something
    // the frontend does in parallel.
    let taken = h
        .app
        .registry
        .take_pending(hrdr_agent::MAIN_KEY)
        .expect("the agent takes it off its own queue");
    h.inject(AgentEvent::Steered(taken.body.display));
    assert_eq!(
        user_entries(&h),
        ["actually, use ripgrep"],
        "displayed at delivery"
    );
    assert!(h.app.pending().is_empty(), "no longer pending");

    // The turn continues; nothing is re-sent when it ends.
    h.app.on_turn_msg(TurnMsg::Done(None));
    assert_eq!(user_entries(&h), ["actually, use ripgrep"], "sent once");
    assert!(!h.app.running(), "no follow-up turn was spawned");
}

/// Esc cancels the turn in flight and hands anything queued behind it back to
/// the composer — neither sent nor lost.
#[tokio::test]
async fn cancelling_returns_pending_steering_to_the_composer() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("never mind");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.steering_len_for_test(), 1);

    h.app.cancel_turn();
    // Off the queue...
    assert!(h.app.pending().is_empty(), "nothing is left queued to fire");
    assert_eq!(h.app.steering_len_for_test(), 0, "the agent's copy too");
    // ...and in front of the user, where they can edit, resend or clear it.
    assert_eq!(h.app.editor.content(), "never mind");
    // Cancel means stop: it must not have started anything.
    assert!(!h.app.running(), "cancel does not launch the next turn");
}

/// Esc interrupts only on a second *consecutive* press: the first arms, and any
/// other key in between disarms — a stray Esc must not kill a long turn.
#[tokio::test]
async fn esc_takes_two_presses_to_interrupt_a_turn() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);

    h.press(KeyCode::Esc);
    assert!(h.app.cancel_armed, "the first press only arms");
    assert!(h.app.running(), "the turn is untouched");

    h.type_str("x");
    assert!(!h.app.cancel_armed, "any other key disarms");
    h.press(KeyCode::Esc);
    assert!(
        h.app.running(),
        "so the next Esc arms again, it doesn't cancel"
    );
    h.press(KeyCode::Esc);
    assert!(!h.app.running(), "two consecutive presses interrupt");
}

/// Ctrl+C reads most-local-first: a non-empty box is a draft to clear; an empty
/// one with something in flight is an interrupt; an empty one with nothing
/// running arms, then confirms, the quit.
#[tokio::test]
async fn ctrl_c_clears_the_draft_then_interrupts_then_quits() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("half-typed");

    h.ctrl('c');
    assert_eq!(h.app.editor.content().trim(), "", "the draft is cleared");
    assert!(h.app.running(), "clearing a draft leaves the turn alone");
    assert!(!h.app.quit_armed, "and doesn't arm the quit");

    h.ctrl('c');
    assert!(!h.app.running(), "an empty box makes Ctrl+C an interrupt");
    assert!(
        !h.app.quit_armed,
        "interrupting doesn't arm the quit either"
    );

    h.ctrl('c');
    assert!(h.app.quit_armed, "idle and empty: the first press arms");
    assert!(!h.app.should_quit);
    h.ctrl('c');
    assert!(h.app.should_quit, "the second consecutive press quits");
}

/// Ctrl+S is a draft stack: it puts a non-empty box aside and hands the newest
/// one back when the box is empty, so several drafts can wait at once.
#[tokio::test]
async fn ctrl_s_stashes_and_pops_drafts() {
    let mut h = Harness::new(vec![]).await;

    h.type_str("first thought");
    h.ctrl('s');
    assert_eq!(h.app.editor.content().trim(), "", "the box is cleared");

    h.type_str("second thought");
    h.ctrl('s');
    assert_eq!(h.app.stash.len(), 2, "the stash stacks up");

    // Empty box: newest first.
    h.ctrl('s');
    assert_eq!(h.app.editor.content().trim(), "second thought");
    // ...and a non-empty box stashes again rather than popping.
    h.ctrl('s');
    assert_eq!(h.app.editor.content().trim(), "");
    h.ctrl('s');
    assert_eq!(h.app.editor.content().trim(), "second thought");

    h.app.editor.set_content("");
    h.ctrl('s');
    assert_eq!(h.app.editor.content().trim(), "first thought");

    // Nothing left to pop: the empty box stays empty.
    h.app.editor.set_content("");
    h.ctrl('s');
    assert_eq!(h.app.editor.content().trim(), "");
    assert!(h.app.stash.is_empty());
}

/// Ctrl+S stashes the whole composer, not only its words: a draft put aside with
/// an image on it comes back with that image, and the draft stashed on top of it
/// comes back with nothing.
///
/// The text and the pending attachments were two pieces of composer state and
/// only one of them was stashed, so popping a *different* draft handed it an
/// image that was never typed with it.
#[tokio::test]
async fn the_stash_carries_each_drafts_own_attachments() {
    let mut h = Harness::new(vec![]).await;
    let m = mock_clipboard(hjkl_clipboard::Capabilities::all());
    m.preset_available(
        hjkl_clipboard::Selection::Clipboard,
        Ok(vec![hjkl_clipboard::MimeType::Png]),
    );
    m.preset_get(
        hjkl_clipboard::Selection::Clipboard,
        hjkl_clipboard::MimeType::Png,
        Ok(png_bytes(64)),
    );
    h.app.clipboard = Some(hjkl_clipboard::Clipboard::with_backend(Box::new(m)));

    // A draft with a picture on it, put aside…
    h.type_str("what is in this");
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1, "the composer holds it");
    h.ctrl('s');
    assert!(
        h.app.pending_attachments.is_empty(),
        "the image went into the stash with the draft it belongs to"
    );

    // …then a plain one on top of it.
    h.type_str("no picture here");
    h.ctrl('s');
    assert_eq!(h.app.stash.len(), 2, "the stash stacks up");

    // Newest first: the plain draft comes back plain.
    h.ctrl('s');
    assert_eq!(h.app.editor.content().trim(), "no picture here");
    assert!(
        h.app.pending_attachments.is_empty(),
        "no image leaked out of the draft underneath it"
    );

    // And the one under it comes back with the image it was typed with.
    h.app.editor.set_content("");
    h.ctrl('s');
    assert_eq!(h.app.editor.content().trim(), "what is in this");
    assert_eq!(h.app.pending_attachments.len(), 1, "its own image is back");
    assert_eq!(h.app.pending_attachments[0].filename(), "pasted-1.png");

    // A box holding only an image is a draft too, so Ctrl+S stashes it rather
    // than reading the empty text as "pop" — which would have to either merge the
    // image into whichever draft came back or drop it.
    h.app.editor.set_content("");
    assert_eq!(h.app.pending_attachments.len(), 1, "still on the composer");
    h.ctrl('s');
    assert!(
        h.app.pending_attachments.is_empty(),
        "an image with no text is stashed, not popped over"
    );
    assert_eq!(h.app.stash.len(), 1);
    h.ctrl('s');
    assert_eq!(h.app.editor.content().trim(), "");
    assert_eq!(h.app.pending_attachments.len(), 1, "and it comes back");
}

/// The input pane's top padding line is a status line for the box: blank while
/// there is nothing to report, "N drafts stashed" while Ctrl+S drafts wait, and
/// "history N/M" while Up/Down browse the recall list (N counting from the
/// newest). Both can show at once.
#[tokio::test]
async fn input_indicator_reports_stash_and_history() {
    let mut h = Harness::new(vec![]).await;

    // Nothing to report: the padding line stays blank (its only content is the
    // pane's left bar).
    let screen = h.render();
    let pad_row = h.app.input_rect.y as usize;
    assert!(
        screen
            .lines()
            .nth(pad_row)
            .unwrap()
            .trim_start_matches(crate::ui::BORDER_BAR)
            .trim()
            .is_empty(),
        "the padding line is blank with nothing to report"
    );

    h.type_str("first thought");
    h.ctrl('s');
    let screen = h.render();
    assert!(screen.contains("1 draft stashed"), "one stash: {screen:?}");

    h.type_str("second thought");
    h.ctrl('s');
    let screen = h.render();
    assert!(
        screen.contains("2 drafts stashed"),
        "two stashes: {screen:?}"
    );

    // Browsing history reports position/total, counting from the newest. The
    // TOTAL is whatever the shared sandbox history file holds (other parallel
    // tests record into it), so assert the selected count, which is
    // deterministic: first Up is always 1, second Up 2.
    h.app.history.record("entry-a");
    h.app.history.record("entry-b");
    h.app.editor.set_content("a draft");
    h.press(KeyCode::Up);
    let screen = h.render();
    assert!(
        screen.contains("history 1/"),
        "first Up lands on the newest: {screen:?}"
    );
    h.press(KeyCode::Up);
    let screen = h.render();
    assert!(
        screen.contains("history 2/"),
        "second Up steps one further back: {screen:?}"
    );

    // Down past the newest restores the draft and leaves browsing.
    h.press(KeyCode::Down);
    h.press(KeyCode::Down);
    let screen = h.render();
    assert!(
        !screen.contains("history 1/") && !screen.contains("history 2/"),
        "browsing ended: {screen:?}"
    );
    assert!(
        screen.contains("2 drafts stashed"),
        "the stash indicator stays: {screen:?}"
    );

    // Popping the stash clears the indicator again.
    h.app.editor.set_content("");
    h.ctrl('s'); // pops "second thought"
    h.app.editor.set_content("");
    h.ctrl('s'); // pops "first thought"
    assert!(h.app.stash.is_empty());
    let screen = h.render();
    assert!(
        !screen.contains("draft stashed"),
        "indicator cleared with the stash: {screen:?}"
    );
}

/// Whatever the user is part-way through typing is newer than what was queued,
/// so it stays last — and the restore must not clobber it.
#[tokio::test]
async fn a_restored_steer_lands_above_what_is_being_typed() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("queued thought");
    h.press(KeyCode::Enter);
    h.type_str("half-typed");

    h.app.cancel_turn();
    assert_eq!(h.app.editor.content(), "queued thought\nhalf-typed");
}

fn queued_peer(body: &str) -> hrdr_agent::Envelope {
    hrdr_agent::Envelope::peer(hrdr_agent::PeerMessage {
        sender: hrdr_agent::PeerIdentity {
            session_id: "peer-session".into(),
            session_name: "review".into(),
            cwd: "repo".into(),
            agent: "reviewer".into(),
            machine: None,
            fingerprint: None,
            harness: None,
        },
        body: body.into(),
        content_type: hrdr_agent::messaging::DEFAULT_CONTENT_TYPE.into(),
        attachments: Vec::new(),
    })
}

#[tokio::test]
async fn provenance_queue_recall_skips_peers_and_preserves_their_order() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    let first = queued_peer("first peer");
    let second = queued_peer("second peer");
    h.app
        .mailbox
        .send(hrdr_agent::Envelope::user(hrdr_agent::Steer::plain(
            "older human",
        )));
    h.app.mailbox.send(first.clone());
    h.app
        .mailbox
        .send(hrdr_agent::Envelope::user(hrdr_agent::Steer::new(
            "expanded human",
            "newer human",
        )));
    h.app.mailbox.send(second.clone());
    h.press(KeyCode::Up);
    assert_eq!(h.app.editor.content(), "newer human");
    h.app.editor.set_content("");
    h.press(KeyCode::Up);
    assert_eq!(h.app.editor.content(), "older human");
    h.app.editor.set_content("");
    assert!(
        !h.app.take_queued_into_input(),
        "peer-only queues cannot be recalled"
    );
    assert_eq!(h.app.editor.content(), "");
    for expected in [first, second] {
        let actual = h.app.registry.take_pending(hrdr_agent::MAIN_KEY).unwrap();
        assert_eq!(actual, expected);
    }
    assert!(h.app.pending().is_empty());
}

#[tokio::test]
async fn provenance_queue_cancel_restores_only_humans_and_reports_discarded_peers() {
    for human in [false, true] {
        let mut h = Harness::new(vec![]).await;
        h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
        {
            h.app.mailbox.send(queued_peer("peer\u{1b}[2J"));
            if human {
                h.app
                    .mailbox
                    .send(hrdr_agent::Envelope::user(hrdr_agent::Steer::new(
                        "expanded",
                        "human draft",
                    )));
            }
            h.app.mailbox.send(queued_peer("another peer"));
        }
        h.app.editor.set_content("typing");
        h.app.cancel_turn();
        assert_eq!(
            h.app.editor.content(),
            if human {
                "human draft\ntyping"
            } else {
                "typing"
            }
        );
        assert!(
            h.app.pending().is_empty(),
            "cancellation drains all provenance"
        );
        let notice = h
            .app
            .transcript()
            .iter()
            .find_map(|entry| match &entry.kind {
                EntryKind::System(text) if text.contains("Discarded 2 queued peer messages") => {
                    Some(text)
                }
                _ => None,
            });
        assert!(notice.is_some(), "peer discards must be visible");
        assert!(!notice.unwrap().contains('\u{1b}'));
    }
}

/// `/clear` replaces the conversation and drains the mailbox with it, so an
/// accepted peer message is discarded — and said so. That holds on an idle
/// session and over a running turn, whose cancel path reports into a transcript
/// the reset wipes.
#[tokio::test]
async fn clear_reports_the_peer_messages_it_discards() {
    for running in [false, true] {
        let mut h = Harness::new(vec![]).await;
        if running {
            h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
        }
        {
            h.app.mailbox.send(queued_peer("first"));
            h.app.mailbox.send(queued_peer("second"));
        }
        h.app.clear_all();
        assert!(
            h.app.mailbox.is_empty(),
            "running={running}: the reset takes every queued message"
        );
        let reported = h
            .app
            .toasts
            .history()
            .any(|toast| toast.body.contains("Discarded 2 queued peer message"));
        assert!(
            reported,
            "running={running}: a peer discard must be visible after the reset"
        );
    }
}

/// Up on an empty box takes a queued message back for editing — and TAKES it,
/// rather than copying it.
#[tokio::test]
async fn up_on_an_empty_box_takes_back_the_queued_message() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("half a thought");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.pending(), ["half a thought"], "queued while running");
    assert_eq!(h.app.editor.content(), "", "and the box was cleared");

    h.press(KeyCode::Up);
    assert_eq!(
        h.app.editor.content(),
        "half a thought",
        "Up brings the queued message back to be edited"
    );
    assert!(
        h.app.pending().is_empty(),
        "and takes it OFF the queue — a copy would be delivered as well as the edit"
    );
}

/// The whole point of taking it off the queue: the edited message is sent once.
///
/// If Up merely copied the text, the queue would still drain the original and the
/// user would see their message twice — once as they first wrote it, once as they
/// meant it.
#[tokio::test]
async fn an_edited_message_is_queued_once_not_twice() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("use the blue one");
    h.press(KeyCode::Enter);

    // Take it back, change it, send it again — still mid-turn, so it re-queues.
    h.press(KeyCode::Up);
    h.app.editor.set_content("use the red one");
    h.press(KeyCode::Enter);

    assert_eq!(
        h.app.pending(),
        ["use the red one"],
        "one message on the queue, and it is the edited one"
    );
}

/// The mailbox is bounded, so a burst past it is refused — visibly, and with no
/// session state left behind. The text goes back into the composer and the pane
/// says why; a message dropped in silence would read back as one that was sent.
///
/// The agent is idle, so this is `send_main`'s turn-opening path: the
/// reservation must come *after* the send, or a refusal would leave a minted id,
/// a turn marked in progress, and a saved mirror naming a message nobody got.
#[tokio::test]
async fn a_message_past_the_mailbox_bound_is_refused_visibly() {
    let mut h = Harness::new(vec![]).await;
    // Peers fill the queue without merging: a burst of human messages is one
    // queued turn, so it could never reach the bound.
    for i in 0..hrdr_agent::seam::MAX_INBOX_MESSAGES {
        assert_eq!(
            h.app.mailbox.send(queued_peer(&format!("peer {i}"))),
            hrdr_agent::messaging::SendStatus::Accepted
        );
    }
    assert!(
        !h.app.running(),
        "the agent is idle, so submitting opens a turn through `send_main`"
    );
    assert!(h.app.state().id.is_none(), "no session has been minted yet");

    h.type_str("one too many");
    h.press(KeyCode::Enter);

    assert_eq!(
        h.app.editor.content(),
        "one too many",
        "the refused message is back where it was typed"
    );
    assert_eq!(
        h.app.mailbox.len(),
        hrdr_agent::seam::MAX_INBOX_MESSAGES,
        "and nothing was queued past the bound"
    );
    assert!(
        h.app.state().id.is_none(),
        "a refused opener must not mint a session id"
    );
    assert!(
        !h.app.state().turn_in_progress,
        "nor leave a turn marked in progress"
    );
}

/// A refused message goes back **whole**: the image the composer held returns
/// with the text, and nothing is added to the transcript claiming the model was
/// shown bytes it never received.
#[tokio::test]
async fn a_refused_message_returns_its_attachment_and_is_not_announced() {
    let mut h = Harness::new(vec![]).await;
    let m = mock_clipboard(hjkl_clipboard::Capabilities::all());
    m.preset_available(
        hjkl_clipboard::Selection::Clipboard,
        Ok(vec![hjkl_clipboard::MimeType::Png]),
    );
    m.preset_get(
        hjkl_clipboard::Selection::Clipboard,
        hjkl_clipboard::MimeType::Png,
        Ok(png_bytes(64)),
    );
    h.app.clipboard = Some(hjkl_clipboard::Clipboard::with_backend(Box::new(m)));

    // A full mailbox: the idle submit's opener cannot be taken.
    for i in 0..hrdr_agent::seam::MAX_INBOX_MESSAGES {
        assert_eq!(
            h.app.mailbox.send(queued_peer(&format!("peer {i}"))),
            hrdr_agent::messaging::SendStatus::Accepted
        );
    }

    h.type_str("look at this");
    h.ctrl(']'); // paste an image onto the composer
    assert_eq!(h.app.pending_attachments.len(), 1, "the composer holds it");
    h.press(KeyCode::Enter);

    assert_eq!(h.app.editor.content(), "look at this", "the text came back");
    assert_eq!(
        h.app.pending_attachments.len(),
        1,
        "and the image came back with it"
    );
    assert_eq!(h.app.pending_attachments[0].filename(), "pasted-1.png");
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Notice(t) if t.starts_with("attached "))),
        "a refused message must not claim the model was shown it"
    );
}

/// A message over the queue's whole budget is refused as too large, not as a
/// full queue: no drain can make room for it, so the pane says to shorten or
/// split it instead of promising a retry that cannot work.
#[tokio::test]
async fn an_oversize_main_message_is_too_large_not_a_full_queue() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    let huge = "x".repeat(hrdr_agent::seam::MAX_INBOX_BYTES);
    h.app.editor.set_content(&huge);
    h.press(KeyCode::Enter);

    assert_eq!(
        h.app.editor.content(),
        huge.as_str(),
        "the message is back where it was typed"
    );
    let toast = h.app.toasts.last_body().unwrap_or_default();
    assert!(
        toast.contains("against the agent's") && toast.contains("shorten it or split"),
        "the pane says what the message costs and what to do about it: {toast}"
    );
    assert!(
        !toast.contains("queue is full"),
        "an empty queue is not the reason: {toast}"
    );
    assert!(h.app.mailbox.is_empty(), "nothing was queued");
}

/// With nothing queued, Up on an empty box is history, exactly as before.
#[tokio::test]
async fn up_on_an_empty_box_with_nothing_queued_still_recalls_history() {
    let mut h = Harness::new(vec![MockReply::Text("answer".to_string())]).await;
    h.submit("an older message").await;
    assert!(h.app.pending().is_empty(), "nothing is queued");

    h.press(KeyCode::Up);
    assert_eq!(
        h.app.editor.content(),
        "an older message",
        "history still answers Up when the queue is empty"
    );
}

/// A half-typed draft in the box is not an invitation to raid the queue: Up with
/// text in it browses history, and what is queued stays queued.
#[tokio::test]
async fn up_with_a_draft_in_the_box_leaves_the_queue_alone() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("queued thought");
    h.press(KeyCode::Enter);
    h.type_str("half-typed");

    h.press(KeyCode::Up);
    assert_eq!(
        h.app.pending(),
        ["queued thought"],
        "the queue is untouched while the box holds a draft"
    );
}

/// A recalled multi-line entry does not trap the arrows: Up/Down keep walking
/// history while a multi-line item is loaded, instead of moving the cursor a
/// line inside it (the old `!contains('\n')` gate stranded the user on the
/// item).
#[tokio::test]
async fn arrows_walk_history_across_multi_line_entries() {
    let mut h = Harness::new(vec![]).await;
    h.app.history.record("entry-a");
    h.app.history.record("multi\nline");

    h.press(KeyCode::Up); // empty box → newest: the multi-line entry
    assert_eq!(h.app.editor.content(), "multi\nline");
    h.press(KeyCode::Up); // ← previously got stuck moving the cursor instead
    assert_eq!(h.app.editor.content(), "entry-a");
    h.press(KeyCode::Down);
    assert_eq!(h.app.editor.content(), "multi\nline");
    h.press(KeyCode::Down); // past the newest → the stashed (empty) draft
    assert_eq!(h.app.editor.content(), "");
}

/// Editing a recalled multi-line entry before stepping on keeps the edit: Down
/// past the newest returns the edited text, not the pre-browsing draft.
#[tokio::test]
async fn editing_a_recalled_multi_line_entry_returns_the_edit() {
    let mut h = Harness::new(vec![]).await;
    h.app.history.record("entry-a");
    h.app.history.record("multi\nline");

    h.press(KeyCode::Up); // → "multi\nline"
    assert_eq!(h.app.editor.content(), "multi\nline");
    h.press(KeyCode::Up); // → "entry-a"
    h.type_str(" + edited");
    h.press(KeyCode::Down); // back to "multi\nline"
    assert_eq!(h.app.editor.content(), "multi\nline");
    h.press(KeyCode::Down); // past the newest → the edited text comes back
    assert_eq!(h.app.editor.content(), "entry-a + edited");
}

/// Several mid-turn submits queue up and are merged into a single message —
/// each line the user types while waiting is one thought, not separate turns.
#[tokio::test]
async fn queued_messages_merge_and_come_back_together() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    for msg in ["one", "two"] {
        h.type_str(msg);
        h.press(KeyCode::Enter);
    }
    // Merged at enqueue time, so only one entry in the queue.
    assert_eq!(h.app.pending(), ["one\ntwo"]);

    // The turn ends: a fresh turn is spawned to drain the queue.
    h.app.on_turn_msg(TurnMsg::Done(None));
    assert!(
        h.app.running(),
        "a fresh turn was spawned to drain the queue"
    );

    // Cancelling hands the merged message back, both lines intact.
    h.app.cancel_turn();
    assert!(h.app.pending().is_empty(), "nothing left on the queue");
    assert_eq!(h.app.editor.content(), "one\ntwo");
}

/// Regression: meta lines, the thinking spinner, stats lines, and queued-message
/// badges each used to render their own ad-hoc chrome at column 0.
#[tokio::test]
async fn every_transcript_row_is_rendered_through_the_block_path() {
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "shell".into(),
            args: r#"{"command":"echo hi"}"#.into(),
        },
        MockReply::Text("done".into()),
    ])
    .await;
    h.submit("run it").await;
    h.app.transcript_mut().push(Entry::diff("+added"));
    h.app.registry.enqueue(
        hrdr_agent::MAIN_KEY,
        hrdr_agent::Envelope::user(hrdr_agent::Steer::plain("queued msg")),
    );

    let mut term = Terminal::new(TestBackend::new(60, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();

    // Only inspect the transcript viewport (above the input box).
    let transcript_rows = h.app.transcript_height;
    for y in 0..transcript_rows {
        let row: String = (0..59)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect();
        if row.trim().is_empty() {
            continue; // blank separator or a block's pad row
        }
        assert!(
            row.starts_with(' ') || row.starts_with(crate::ui::BORDER_BAR),
            "row {y} paints at column 0, outside the block: {row:?}"
        );
    }
}

/// The status bar's token counters survive a save/resume: cumulative in/out and
/// the last call's context size come back, rather than restarting at zero.
#[tokio::test]
async fn resume_restores_the_status_bar_token_counters() {
    let mut h = Harness::new(vec![MockReply::Text("hello".into())]).await;
    h.submit("hi").await;

    let usage = h.app.state().usage.clone();
    assert!(
        usage.tokens_in > 0 && usage.tokens_out > 0,
        "turn accumulated tokens"
    );
    assert!(usage.last().is_some(), "turn reported usage");

    let mut h2 = Harness::new(vec![]).await;
    assert_eq!(
        h2.app.state().usage.tokens_in,
        0,
        "fresh app starts at zero"
    );
    let state = hrdr_app::SessionState {
        cwd: h2.app.current_cwd(),
        messages: vec![hrdr_agent::Message::system("sys")],
        transcript: h.app.transcript().clone(),
        usage: usage.clone(),
        ..Default::default()
    };
    h2.app
        .apply_session("chat".to_string(), hrdr_app::Session::new(state));

    assert_eq!(h2.app.state().usage.tokens_in, usage.tokens_in);
    assert_eq!(h2.app.state().usage.tokens_out, usage.tokens_out);
    assert_eq!(
        h2.app.state().usage.last(),
        usage.last(),
        "context size restored"
    );
}

/// A session's saved `context_window` fills in the status bar's "of Y" only
/// when the live endpoint hasn't already told us the real one.
#[tokio::test]
async fn a_saved_context_window_never_clobbers_the_probed_one() {
    let mut h = Harness::new(vec![]).await;
    let probed = h.app.state().usage.context_window;
    assert!(probed.is_some(), "the harness config sets a context window");

    let cwd = h.app.current_cwd();
    let model = h.app.state().model.clone();
    let session = |window: Option<u32>| {
        hrdr_app::Session::new(hrdr_app::SessionState {
            cwd: cwd.clone(),
            model: model.clone(),
            messages: vec![hrdr_agent::Message::system("sys")],
            usage: hrdr_app::SessionUsage {
                context_window: window,
                ..Default::default()
            },
            ..Default::default()
        })
    };

    // A stale saved window loses to the one we already know.
    h.app.apply_session("chat".to_string(), session(Some(999)));
    assert_eq!(
        h.app.state().usage.context_window,
        probed,
        "probed window wins"
    );

    // With none known, the saved one fills in.
    h.app.state_mut().usage.context_window = None;
    h.app.apply_session("chat".to_string(), session(Some(999)));
    assert_eq!(
        h.app.state().usage.context_window,
        Some(999),
        "saved window fills the gap"
    );
}

/// On startup the endpoint is asked for the model's context window, so the
/// status bar's gauge has an "of Y" side without one being configured.
///
/// Regression: the only context probe ran on a `/model` switch, so a session
/// against an endpoint that advertises its window (vLLM's `max_model_len` here)
/// still opened with a bare token count and no compaction threshold.
#[tokio::test]
async fn the_context_window_is_probed_from_the_endpoint_on_startup() {
    let mut h = Harness::new(vec![]).await;

    // Nothing configured: the probe asks the endpoint and posts what it says.
    h.app.state_mut().usage.context_window = None;
    h.app.spawn_context_probe();
    let msg = tokio::time::timeout(std::time::Duration::from_secs(5), h.rx.recv())
        .await
        .expect("the probe posts a context window")
        .expect("the channel is open");
    assert!(
        matches!(msg, TurnMsg::ContextWindow(hrdr_app::PaneId::MAIN, _, w) if w == MOCK_CONTEXT_WINDOW),
        "the probe posts the endpoint's advertised window"
    );
    h.app.on_turn_msg(msg);
    assert_eq!(
        h.app.state().usage.context_window,
        Some(MOCK_CONTEXT_WINDOW),
        "the probed window reaches the status bar"
    );

    // Already known (config, provider entry, or restored session): left alone,
    // and no request is made.
    h.app.state_mut().usage.context_window = Some(1000);
    h.app.spawn_context_probe();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(300), h.rx.recv())
            .await
            .is_err(),
        "a configured window is not re-probed"
    );
    assert_eq!(h.app.state().usage.context_window, Some(1000));
}

/// Take the startup context probe's answer off the channel without applying it,
/// so a test can deliver it late.
async fn take_context_probe_answer(h: &mut Harness) -> TurnMsg {
    h.app.state_mut().usage.context_window = None;
    h.app.spawn_context_probe();
    let msg = tokio::time::timeout(std::time::Duration::from_secs(5), h.rx.recv())
        .await
        .expect("the probe posts a context window")
        .expect("the channel is open");
    assert!(
        matches!(&msg, TurnMsg::ContextWindow(hrdr_app::PaneId::MAIN, _, w) if *w == MOCK_CONTEXT_WINDOW),
        "the probe posts the endpoint's advertised window"
    );
    msg
}

/// Let the task that hands a probed window to the agent run to completion.
async fn let_the_window_reach_the_agent() {
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
}

/// The answer a probe gives is about the model it asked about: one that lands after
/// a startup auto-resume swapped a saved session in leaves the resumed window alone,
/// on the status bar and on the agent.
///
/// Regression: a session resumed onto a 1M-window model kept auto-compacting at
/// the threshold of the launch model's 200k window, because the launch model's
/// late probe answer overwrote the restored window (and latched the agent as
/// probed, so nothing corrected it afterwards).
#[tokio::test]
async fn a_probe_answer_for_a_model_the_agent_has_left_is_dropped() {
    let mut h = Harness::with_offline_zen(vec![]).await;
    let late = take_context_probe_answer(&mut h).await;

    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: "zen://pro".parse().unwrap(),
        messages: vec![hrdr_agent::Message::system("saved system")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(1_000_000),
            ..Default::default()
        },
        ..Default::default()
    };
    h.app.auto_resume_state(saved, "resumed-1m".to_string());
    h.settle_switch().await;
    h.app.sync_panes();
    assert_eq!(h.app.state().usage.context_window, Some(1_000_000));
    assert_eq!(h.app.agent.lock().await.context_window(), Some(1_000_000));

    h.app.on_turn_msg(late);
    let_the_window_reach_the_agent().await;
    h.app.sync_panes();

    assert_eq!(
        h.app.agent.lock().await.context_window(),
        Some(1_000_000),
        "the agent keeps the resumed model's window"
    );
    assert_eq!(
        h.app.state().usage.context_window,
        Some(1_000_000),
        "the status bar keeps the resumed model's window"
    );
}

/// A probe answer for the model the agent is still on reaches both the status bar
/// and the agent, which compacts against it.
#[tokio::test]
async fn a_probe_answer_for_the_current_model_reaches_the_pane_and_the_agent() {
    let mut h = Harness::new(vec![]).await;
    h.app.agent.lock().await.set_context_window(None);
    let answer = take_context_probe_answer(&mut h).await;

    // The status bar takes it on the spot, not by way of the agent's registry
    // entry once the hand-off below has run.
    h.app.on_turn_msg(answer);
    assert_eq!(
        h.app.state().usage.context_window,
        Some(MOCK_CONTEXT_WINDOW),
        "the probed window reaches the status bar"
    );

    let_the_window_reach_the_agent().await;
    assert_eq!(
        h.app.agent.lock().await.context_window(),
        Some(MOCK_CONTEXT_WINDOW),
        "the probed window reaches the agent"
    );
}

/// Where the `session_start` hook of [`startup_checks_app`] saves its payload,
/// relative to the session's cwd.
const SESSION_START_PAYLOAD: &str = "session-start.json";

/// An app launched on `launch` with startup `auto_resume` deferred the way
/// `hrdr_tui::run` defers it, and one `session_start` hook that saves the payload
/// it is given to [`SESSION_START_PAYLOAD`].
///
/// `local` is defined as a provider table pointing at `base_url`: a resume onto
/// another `local://` model switches the agent, and a switch re-resolves the
/// endpoint from the provider, never from `AgentConfig::base_url`.
fn startup_checks_app(base_url: String, cwd: std::path::PathBuf, launch: &str) -> App {
    startup_checks_app_with(base_url, cwd, launch, |_| {})
}

/// [`startup_checks_app`] with the config open to the caller.
fn startup_checks_app_with(
    base_url: String,
    cwd: std::path::PathBuf,
    launch: &str,
    configure: impl FnOnce(&mut AgentConfig),
) -> App {
    let mut config = AgentConfig {
        base_url: base_url.clone(),
        model: launch.parse().unwrap(),
        cwd,
        sandbox: hrdr_tools::SandboxMode::None,
        hooks: vec![hrdr_agent::HookConfig {
            event: Some("session_start".to_string()),
            on: "*".to_string(),
            glob: None,
            run: format!("cat > {SESSION_START_PAYLOAD}"),
            timeout_secs: None,
            timeout_ms: None,
        }],
        ..Default::default()
    };
    config.providers.insert(
        "local".to_string(),
        hrdr_agent::ProviderConfig {
            base_url,
            ..Default::default()
        },
    );
    configure(&mut config);
    let ui = hrdr_app::UiConfig {
        auto_resume: true,
        ..Default::default()
    };
    App::new_with_options(config, ui, TEST_LOGO, false, true).unwrap()
}

/// The model the `session_start` hook was told about, once it has run.
fn session_start_model(cwd: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(cwd.join(SESSION_START_PAYLOAD)).ok()?;
    let payload: serde_json::Value = serde_json::from_str(&text).ok()?;
    payload["model"].as_str().map(str::to_string)
}

/// Apply every message `app` is sent, noting the model each context-probe answer
/// names in `probed`, until `done` holds — or, with `done` never holding, until a
/// [`TurnMsg::AutoResumeLoaded`] arrives, which is returned unapplied.
async fn drive_startup(
    app: &mut App,
    rx: &mut mpsc::Receiver<TurnMsg>,
    probed: &mut Vec<hrdr_agent::ModelRef>,
    what: &str,
    done: impl Fn(&App, &[hrdr_agent::ModelRef]) -> bool,
) -> Option<TurnMsg> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !done(app, probed) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        // A short wait, so a hook's file is looked for between messages.
        let Ok(msg) = tokio::time::timeout(std::time::Duration::from_millis(20), rx.recv()).await
        else {
            continue;
        };
        let msg = msg.expect("the channel is open");
        match msg {
            msg @ TurnMsg::AutoResumeLoaded { .. } => return Some(msg),
            TurnMsg::ContextWindow(pane, model, window) => {
                probed.push(model.clone());
                app.on_turn_msg(TurnMsg::ContextWindow(pane, model, window));
            }
            other => app.on_turn_msg(other),
        }
    }
    None
}

/// The startup checks (health check, context probe, `session_start` hooks) wait
/// for startup auto-resume and for the identity switch of the session it adopted;
/// then the `session_start` hook is told the resumed model, no context-probe
/// answer names the launch model the resume replaced, and the window the agent
/// and the status bar end with is the one probed for the resumed model.
///
/// Regression: they started with the launch config's fresh session while the
/// auto-resume lookup was in flight, so a session resumed onto another model
/// was probed, hooked and health-checked as the launch model.
#[tokio::test]
async fn startup_checks_wait_for_auto_resume_and_the_hook_sees_the_resumed_model() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let saved_id = save_hub_test_session(&mock.base_url, &cwd.display().to_string(), "Resumed");
    let mut app = startup_checks_app(mock.base_url.clone(), cwd.clone(), "local://launch-model");
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    let mut probed = Vec::new();

    app.spawn_auto_resume();
    app.spawn_startup_checks();
    assert!(
        app.deferred_startup_checks,
        "the startup checks wait while auto-resume is in flight"
    );

    let loaded = drive_startup(&mut app, &mut rx, &mut probed, "auto-resume", |_, _| false)
        .await
        .expect("auto-resume reports what it found");
    app.on_turn_msg(loaded);
    assert_eq!(app.state().id.as_deref(), Some(saved_id.as_str()));
    assert!(
        app.deferred_startup_checks,
        "the startup checks wait for the resumed session's identity switch too"
    );

    drive_startup(
        &mut app,
        &mut rx,
        &mut probed,
        "the session_start hook",
        |_, _| session_start_model(&cwd).is_some(),
    )
    .await;
    assert!(!app.deferred_startup_checks);
    assert_eq!(
        session_start_model(&cwd).as_deref(),
        Some("test-model"),
        "the session_start hook runs for the resumed model"
    );
    assert!(
        probed.iter().all(|m| m.model() == "test-model"),
        "no context probe asks about the launch model, got {probed:?}"
    );
    assert_eq!(
        app.agent.lock().await.context_window(),
        Some(MOCK_CONTEXT_WINDOW),
        "the agent holds the window probed for the resumed model"
    );
    assert_eq!(
        app.state().usage.context_window,
        Some(MOCK_CONTEXT_WINDOW),
        "the status bar shows the window probed for the resumed model"
    );
}

/// Save a `local://test-model` session for `cwd` that carries a saved context
/// window of `saved_window`, and return its id.
fn save_session_with_window(base_url: &str, cwd: &str, saved_window: u32) -> String {
    let mut saved = hrdr_app::SessionState {
        name: "Stale window".to_string(),
        cwd: cwd.to_string(),
        model: "local://test-model".parse().unwrap(),
        base_url: base_url.to_string(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("earlier prompt"),
            hrdr_agent::Message::assistant("earlier reply"),
        ],
        transcript: vec![Entry::user("earlier prompt")],
        ..Default::default()
    };
    saved.usage.context_window = Some(saved_window);
    hrdr_app::save_session(&saved, true)
        .unwrap()
        .unwrap()
        .id
        .clone()
}

/// A stale window saved with a session the resume switches onto, far larger than
/// the one its model's endpoint reports.
const STALE_SAVED_WINDOW: u32 = 200_000;

/// A session resumed onto another model ends with the window derived for that
/// model, not the stale one its file saved, on the agent (whose auto-compaction
/// threshold it sets) and on the status bar alike.
///
/// Regression: the saved window outranked a freshly derived one, so the resume
/// switch adopted it as the agent's window and never probed the endpoint.
#[tokio::test]
async fn a_resume_switch_derives_the_resumed_models_window_over_the_saved_one() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let saved_id = save_session_with_window(
        &mock.base_url,
        &cwd.display().to_string(),
        STALE_SAVED_WINDOW,
    );
    let mut app = startup_checks_app(mock.base_url.clone(), cwd.clone(), "local://launch-model");
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    let mut probed = Vec::new();

    app.spawn_auto_resume();
    app.spawn_startup_checks();
    let loaded = drive_startup(&mut app, &mut rx, &mut probed, "auto-resume", |_, _| false)
        .await
        .expect("auto-resume reports what it found");
    app.on_turn_msg(loaded);
    assert_eq!(app.state().id.as_deref(), Some(saved_id.as_str()));
    assert!(app.adoption_switch.is_some(), "the resume switches models");

    drive_startup(
        &mut app,
        &mut rx,
        &mut probed,
        "the resume switch to settle",
        |app, _| app.adoption_switch.is_none(),
    )
    .await;
    assert_eq!(
        app.agent.lock().await.context_window(),
        Some(MOCK_CONTEXT_WINDOW),
        "the agent compacts at the resumed model's own window"
    );
    assert_eq!(app.state().usage.context_window, Some(MOCK_CONTEXT_WINDOW));
}

/// A session resumed onto the model the agent is already on (no switch) also
/// ends with the window derived for it rather than the stale saved one.
///
/// Regression: the saved window became the pane's, which kept the startup probe
/// from asking, and the agent was never told a window at all.
#[tokio::test]
async fn a_resume_without_a_switch_derives_the_window_over_the_saved_one() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let saved_id = save_session_with_window(
        &mock.base_url,
        &cwd.display().to_string(),
        STALE_SAVED_WINDOW,
    );
    let mut app = startup_checks_app(mock.base_url.clone(), cwd.clone(), "local://test-model");
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    let mut probed = Vec::new();

    app.spawn_auto_resume();
    app.spawn_startup_checks();
    let loaded = drive_startup(&mut app, &mut rx, &mut probed, "auto-resume", |_, _| false)
        .await
        .expect("auto-resume reports what it found");
    app.on_turn_msg(loaded);
    assert_eq!(app.state().id.as_deref(), Some(saved_id.as_str()));
    assert!(app.adoption_switch.is_none(), "the agent is already on it");

    drive_startup(
        &mut app,
        &mut rx,
        &mut probed,
        "the re-derived window",
        |app, _| app.state().usage.context_window == Some(MOCK_CONTEXT_WINDOW),
    )
    .await;
    // The agent is handed the same answer on a task of its own.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while app.agent.lock().await.context_window() != Some(MOCK_CONTEXT_WINDOW) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the agent never got the re-derived window"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// A session resumed onto another provider leaves the pane's (and so the saved
/// session's) endpoint on the resumed provider's, which is also the agent's.
#[tokio::test]
async fn a_resume_switch_moves_the_session_endpoint_to_the_resumed_provider() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let launch = MockServer::start(vec![]).await;
    let resumed = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let mut saved = hrdr_app::SessionState {
        name: "Other provider".to_string(),
        cwd: cwd.display().to_string(),
        model: "other://test-model".parse().unwrap(),
        base_url: resumed.base_url.clone(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("earlier prompt"),
            hrdr_agent::Message::assistant("earlier reply"),
        ],
        transcript: vec![Entry::user("earlier prompt")],
        ..Default::default()
    };
    saved.usage.context_window = Some(STALE_SAVED_WINDOW);
    hrdr_app::save_session(&saved, true).unwrap().unwrap();
    let mut app = startup_checks_app_with(
        launch.base_url.clone(),
        cwd.clone(),
        "local://test-model",
        |config| {
            config.providers.insert(
                "other".to_string(),
                hrdr_agent::ProviderConfig {
                    base_url: resumed.base_url.clone(),
                    ..Default::default()
                },
            );
        },
    );
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    let mut probed = Vec::new();

    app.spawn_auto_resume();
    app.spawn_startup_checks();
    let loaded = drive_startup(&mut app, &mut rx, &mut probed, "auto-resume", |_, _| false)
        .await
        .expect("auto-resume reports what it found");
    app.on_turn_msg(loaded);
    drive_startup(
        &mut app,
        &mut rx,
        &mut probed,
        "the resume switch to settle",
        |app, _| app.adoption_switch.is_none(),
    )
    .await;
    assert_eq!(
        app.agent.lock().await.endpoint_base_url(),
        resumed.base_url,
        "the agent talks to the resumed provider"
    );
    assert_eq!(
        app.state().base_url,
        resumed.base_url,
        "the session records the endpoint the agent talks to"
    );
}

/// A resume onto the built-in `openai` with an OpenAI OAuth login (and no key)
/// leaves the pane on the Codex endpoint the agent is switched to, not on the
/// provider's API-key endpoint from the config.
///
/// Regression: the switch judged "is the provider moving?" against the chrome,
/// which a resume has already put on the saved identity, so it reported no
/// endpoint, and the pane kept the config's `api.openai.com` — the endpoint
/// without the OAuth derivation — while the agent talked to the Codex backend.
#[tokio::test]
async fn a_resume_onto_openai_oauth_shows_the_endpoint_the_agent_uses() {
    let _data_home = isolated_data_home();
    let creds = hrdr_agent::OAuthCreds {
        access: "acc".into(),
        refresh: "ref".into(),
        expires_ms: u64::MAX / 2,
        account_id: None,
    };
    hrdr_agent::save_oauth("openai", &creds, false).expect("seed openai oauth");
    let mut h = Harness::new(vec![]).await;
    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: "openai://gpt-5.5".parse().unwrap(),
        messages: vec![hrdr_agent::Message::system("sys")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(STALE_SAVED_WINDOW),
            ..Default::default()
        },
        ..Default::default()
    };
    h.app.auto_resume_state(saved, "old".to_string());
    h.settle_switch().await;
    h.app.sync_panes();

    let endpoint = h.app.agent.lock().await.endpoint_base_url();
    assert_eq!(endpoint, hrdr_agent::CHATGPT_CODEX_BASE_URL);
    assert_eq!(
        h.app.state().base_url,
        endpoint,
        "the pane names the endpoint the agent talks to"
    );
}

/// A `/model` switch that stays on one provider still moves the pane to the
/// endpoint the agent adopts: here an OpenAI OAuth login appears between the
/// launch and the switch, so `openai` moves from the endpoint it launched on to the
/// Codex backend without its name changing.
///
/// Regression: the switch posted an endpoint only when the provider name changed,
/// so the pane went on naming the old endpoint.
#[tokio::test]
async fn a_same_provider_switch_shows_the_endpoint_the_agent_moves_to() {
    let _data_home = isolated_data_home();
    let mut h = Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, |config| {
        config.model = "openai://gpt-5".parse().unwrap()
    })
    .await;
    let launched = h.app.state().base_url.clone();
    assert_ne!(launched, hrdr_agent::CHATGPT_CODEX_BASE_URL);
    let creds = hrdr_agent::OAuthCreds {
        access: "acc".into(),
        refresh: "ref".into(),
        expires_ms: u64::MAX / 2,
        account_id: None,
    };
    hrdr_agent::save_oauth("openai", &creds, false).expect("seed openai oauth");

    h.app
        .apply_model_choice_for_test("openai", "gpt-5.5", Some(400_000));
    h.settle_switch().await;
    h.app.sync_panes();

    let endpoint = h.app.agent.lock().await.endpoint_base_url();
    assert_eq!(endpoint, hrdr_agent::CHATGPT_CODEX_BASE_URL);
    assert_eq!(
        h.app.state().base_url,
        endpoint,
        "the pane names the endpoint the agent moved to"
    );
}

/// With no saved session to resume, the startup checks run for the launch model
/// once auto-resume has found nothing.
#[tokio::test]
async fn startup_checks_run_for_the_launch_model_when_there_is_nothing_to_resume() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let mut app = startup_checks_app(mock.base_url.clone(), cwd.clone(), "local://test-model");
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    let mut probed = Vec::new();

    app.spawn_auto_resume();
    app.spawn_startup_checks();
    assert!(app.deferred_startup_checks);
    let loaded = drive_startup(&mut app, &mut rx, &mut probed, "auto-resume", |_, _| false)
        .await
        .expect("auto-resume reports what it found");
    app.on_turn_msg(loaded);
    assert!(app.state().id.is_none(), "there was nothing to resume");
    assert!(
        !app.deferred_startup_checks,
        "the startup checks start once auto-resume found nothing"
    );

    drive_startup(
        &mut app,
        &mut rx,
        &mut probed,
        "the context probe and the session_start hook",
        |_, probed| !probed.is_empty() && session_start_model(&cwd).is_some(),
    )
    .await;
    assert_eq!(
        probed,
        vec![
            "local://test-model"
                .parse::<hrdr_agent::ModelRef>()
                .unwrap()
        ],
        "the context probe asks about the launch model"
    );
    assert_eq!(app.state().usage.context_window, Some(MOCK_CONTEXT_WINDOW));
    assert_eq!(session_start_model(&cwd).as_deref(), Some("test-model"));
}

/// `/new` cancelling a startup auto-resume that has not started yet still runs
/// the startup checks it held back, for the fresh session.
#[tokio::test]
async fn startup_checks_run_once_new_cancels_a_pending_auto_resume() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let mut app = startup_checks_app(mock.base_url.clone(), cwd.clone(), "local://test-model");
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    let mut probed = Vec::new();

    assert!(app.pending_auto_resume);
    app.spawn_startup_checks();
    assert!(app.deferred_startup_checks);

    app.submit_input("/new".to_string());
    assert!(!app.pending_auto_resume);
    assert!(
        !app.deferred_startup_checks,
        "/new cancelling auto-resume starts the startup checks"
    );
    drive_startup(
        &mut app,
        &mut rx,
        &mut probed,
        "the context probe and the session_start hook",
        |_, probed| !probed.is_empty() && session_start_model(&cwd).is_some(),
    )
    .await;
    assert_eq!(session_start_model(&cwd).as_deref(), Some("test-model"));
}

/// The window [`save_refused_resume_session`] saves: one the probe never
/// answers, so a pane still showing it is still on the saved session's chrome.
const REFUSED_RESUME_SAVED_WINDOW: u32 = 1_000;

/// Save a session on `anthropic://default`, which the agent refuses to adopt (no
/// unnamed model on the native Anthropic backend) without any network: it is not
/// a ChatGPT identity, so nothing is fetched to confirm it. Returns its id.
fn save_refused_resume_session(cwd: &std::path::Path, base_url: &str) -> String {
    let saved = hrdr_app::SessionState {
        name: "Unnamed Anthropic".to_string(),
        cwd: cwd.display().to_string(),
        model: "anthropic://default".parse().unwrap(),
        base_url: base_url.to_string(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("earlier prompt"),
            hrdr_agent::Message::assistant("earlier reply"),
        ],
        transcript: vec![Entry::user("earlier prompt")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(REFUSED_RESUME_SAVED_WINDOW),
            ..Default::default()
        },
        ..Default::default()
    };
    hrdr_app::save_session(&saved, true)
        .unwrap()
        .unwrap()
        .id
        .clone()
}

/// A resume whose identity switch is refused still releases the startup checks
/// it held. The saved session is one the agent refuses
/// ([`save_refused_resume_session`]); the agent stays on the launch model, the
/// chrome goes back to it, and the checks run for that.
#[tokio::test]
async fn a_refused_resume_switch_still_releases_the_startup_checks() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let saved_id = save_refused_resume_session(&cwd, &mock.base_url);
    let mut app = startup_checks_app(mock.base_url.clone(), cwd.clone(), "local://test-model");
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    let mut probed = Vec::new();

    app.spawn_auto_resume();
    app.spawn_startup_checks();
    let loaded = drive_startup(&mut app, &mut rx, &mut probed, "auto-resume", |_, _| false)
        .await
        .expect("auto-resume reports what it found");
    app.on_turn_msg(loaded);
    assert_eq!(app.state().id.as_deref(), Some(saved_id.as_str()));
    assert!(
        app.adoption_switch.is_some(),
        "the resume started a switch onto the saved identity"
    );
    assert!(app.deferred_startup_checks);

    drive_startup(
        &mut app,
        &mut rx,
        &mut probed,
        "a context window and the session_start hook",
        |app, _| app.state().usage.context_window.is_some() && session_start_model(&cwd).is_some(),
    )
    .await;
    assert!(app.adoption_switch.is_none());
    assert!(
        !app.deferred_startup_checks,
        "the refused switch's completion releases the startup checks"
    );
    assert_eq!(
        app.agent.lock().await.model_ref().to_string(),
        "local://test-model",
        "the switch was refused, so the agent stayed on the launch model"
    );
    assert_eq!(session_start_model(&cwd).as_deref(), Some("test-model"));
    // The chrome is back on the identity the agent stayed on, so the startup
    // probe's answer for it is taken rather than dropped as another model's.
    assert_eq!(app.state().model.to_string(), "local://test-model");
    assert_eq!(app.state().base_url, mock.base_url);
    assert_eq!(app.state().usage.context_window, Some(MOCK_CONTEXT_WINDOW));
    // And the session's file records the identity that actually ran.
    app.autosave();
    app.await_saves().await.expect("the save lands");
    let file = hrdr_app::Session::load(&cwd.display().to_string(), &saved_id, true).unwrap();
    assert_eq!(file.state.model.to_string(), "local://test-model");
    // The health check is spawned first of the checks, and with no credential to
    // look up it answers without touching the network: anything it had to say is
    // queued by the time the hook has run.
    while let Ok(msg) = rx.try_recv() {
        app.on_turn_msg(msg);
    }
    let toasts: Vec<String> = app.toasts.history().map(|t| t.display_body()).collect();
    assert!(
        !toasts.iter().any(|t| t.contains("no API key")),
        "the health check is about the endpoint the agent stayed on, got {toasts:?}"
    );
}

/// A refused resume switch puts the chrome back on what the agent is actually
/// on, read when the refusal happens: a switch queued ahead of the adoption that
/// lands first is what the agent stayed on, not the identity it had when the
/// resume started.
#[tokio::test]
async fn a_refused_resume_switch_restores_the_identity_a_queued_switch_left() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    save_refused_resume_session(&cwd, &mock.base_url);
    let mut app = startup_checks_app(mock.base_url.clone(), cwd.clone(), "local://test-model");
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    let mut probed = Vec::new();

    app.spawn_auto_resume();
    app.spawn_startup_checks();
    let loaded = drive_startup(&mut app, &mut rx, &mut probed, "auto-resume", |_, _| false)
        .await
        .expect("auto-resume reports what it found");
    // Queued on the agent's lock ahead of the adoption's own switch: neither
    // task runs until this test yields.
    {
        let mut host = super::commands::TuiHost {
            app: &mut app,
            from_hub: false,
            hub_error: None,
        };
        hrdr_app::restore_session_provider(&mut host, "local", "other-model".to_string(), None)
            .expect("the queued switch starts");
    }
    app.on_turn_msg(loaded);
    assert!(app.adoption_switch.is_some());

    drive_startup(
        &mut app,
        &mut rx,
        &mut probed,
        "the session_start hook",
        |_, _| session_start_model(&cwd).is_some(),
    )
    .await;
    assert!(app.adoption_switch.is_none());
    assert_eq!(
        app.agent.lock().await.model_ref().to_string(),
        "local://other-model",
        "the queued switch landed and the resume's was refused"
    );
    assert_eq!(app.state().model.to_string(), "local://other-model");
    assert_eq!(app.state().base_url, mock.base_url);
    assert_eq!(app.state().usage.context_window, Some(MOCK_CONTEXT_WINDOW));
}

/// Only the completion carrying the adoption switch's own token releases the
/// startup checks it held, and it releases them whether the switch succeeded or
/// failed: the failed one here is `SwitchCompletion::default()`, a refusal with
/// no identity to put back. A completion for another switch leaves them held.
#[tokio::test]
async fn only_the_adoption_switch_s_own_completion_releases_the_startup_checks() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let mut app = startup_checks_app(mock.base_url.clone(), cwd.clone(), "local://test-model");
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    let mut probed = Vec::new();
    app.cancel_pending_auto_resume();
    app.adoption_switch = Some(7);
    app.spawn_startup_checks();
    assert!(app.deferred_startup_checks);

    app.on_turn_msg(TurnMsg::SwitchComplete(
        hrdr_app::PaneId::MAIN,
        6,
        hrdr_app::SwitchCompletion::default(),
    ));
    assert!(
        app.deferred_startup_checks,
        "another switch's completion leaves the startup checks held"
    );

    app.on_turn_msg(TurnMsg::SwitchComplete(
        hrdr_app::PaneId::MAIN,
        7,
        hrdr_app::SwitchCompletion::default(),
    ));
    assert!(app.adoption_switch.is_none());
    assert!(
        !app.deferred_startup_checks,
        "the adoption switch's failed completion releases the startup checks"
    );
    drive_startup(
        &mut app,
        &mut rx,
        &mut probed,
        "the context probe and the session_start hook",
        |_, probed| !probed.is_empty() && session_start_model(&cwd).is_some(),
    )
    .await;
    assert_eq!(session_start_model(&cwd).as_deref(), Some("test-model"));
}

/// Typing a prompt while the startup auto-resume lookup is in flight cancels it
/// and releases the startup checks it held, for the fresh session.
#[tokio::test]
async fn startup_checks_run_once_input_cancels_an_in_flight_auto_resume() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![MockReply::Text("fresh reply".into())]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let mut app = startup_checks_app(mock.base_url.clone(), cwd.clone(), "local://test-model");
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    let mut probed = Vec::new();

    app.spawn_auto_resume();
    app.spawn_startup_checks();
    assert!(app.auto_resume_in_flight);
    assert!(app.deferred_startup_checks);

    app.submit_input("fresh prompt".to_string());
    assert!(!app.auto_resume_in_flight);
    assert!(
        !app.deferred_startup_checks,
        "input cancelling auto-resume starts the startup checks"
    );
    // The cancelled lookup still reports; its stale answer is applied (and
    // dropped) like any other message.
    while let Some(stale) = drive_startup(
        &mut app,
        &mut rx,
        &mut probed,
        "the context probe and the session_start hook",
        |_, probed| !probed.is_empty() && session_start_model(&cwd).is_some(),
    )
    .await
    {
        app.on_turn_msg(stale);
    }
    assert_eq!(session_start_model(&cwd).as_deref(), Some("test-model"));
    if app.running() {
        app.cancel_turn();
    }
}

/// While a turn holds the agent lock, the tools' cwd is the one the app last
/// moved to — not the process cwd, which `/cwd` and resume never move. The
/// `@file` index, a `!command` and a paste all resolve against it.
#[tokio::test]
async fn the_tools_cwd_survives_a_held_agent_lock() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let moved = tempfile::tempdir().unwrap();
    let moved = moved.path().to_path_buf();
    assert_ne!(Some(moved.clone()), std::env::current_dir().ok());
    h.app.apply_cwd(moved.clone());
    let agent = h.app.agent.clone();
    let _turn = agent.lock().await;
    assert_eq!(h.app.tools_cwd(), moved);
}

/// Mid-turn durability: a `History` snapshot (emitted after each committed
/// tool round) persists the session *while the turn is still running* — the
/// regular autosave can't (the turn holds the agent lock). A crash mid-turn
/// then loses at most the round in flight.
#[tokio::test]
async fn history_snapshot_persists_the_session_mid_turn() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;

    // Simulate a running turn: the turn task would hold the agent lock; here
    // the flag alone shows the regular autosave path is not what saves us.
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.app.push_entry(Entry::user("do the thing"));
    let snapshot = vec![
        hrdr_agent::Message::user("do the thing"),
        hrdr_agent::Message::assistant("on it"),
    ];
    h.inject(hrdr_agent::AgentEvent::History(std::sync::Arc::new(
        snapshot.clone(),
    )));

    let id = h
        .app
        .state()
        .id
        .clone()
        .expect("the mid-turn snapshot assigned a session id");
    let loaded = hrdr_app::Session::load(&h.app.current_cwd(), &id, true)
        .expect("session file written mid-turn");
    assert_eq!(
        loaded.state.messages.len(),
        snapshot.len(),
        "the snapshot's messages were persisted"
    );
}

/// A tool round that only adds messages appends them to the round journal and
/// leaves the session `.json` untouched; a load still sees every message. A
/// history the round did not simply extend — a compaction rewrote it — gets a
/// full save, which folds the journal in and removes it.
#[tokio::test]
async fn a_growing_history_journals_rounds_and_a_rewrite_saves_whole() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    let round = |messages: Vec<hrdr_agent::Message>| {
        hrdr_agent::AgentEvent::History(std::sync::Arc::new(messages))
    };
    let first = vec![
        hrdr_agent::Message::user("do the thing"),
        hrdr_agent::Message::assistant("on it"),
    ];
    h.inject(round(first.clone()));
    h.save_drain().await;
    let id = h
        .app
        .state()
        .id
        .clone()
        .expect("the first round minted an id");
    let cwd = h.app.current_cwd();
    let json = hrdr_app::session_file_path(&cwd, &id);
    let journal = json.with_file_name(format!("{id}.rounds"));
    let written = std::fs::read(&json).unwrap();
    assert!(!journal.exists(), "the first round is a full save");

    let mut grown = first.clone();
    grown.push(hrdr_agent::Message::assistant("step two"));
    grown.push(hrdr_agent::Message::assistant("step three"));
    h.inject(round(grown.clone()));
    h.save_drain().await;
    assert_eq!(
        std::fs::read(&json).unwrap(),
        written,
        "the .json was not rewritten"
    );
    assert!(journal.exists(), "the round went to the journal");
    let loaded = hrdr_app::Session::load(&cwd, &id, true).unwrap();
    assert_eq!(loaded.state.messages.len(), grown.len());

    // Longer than what the app holds, so only the anchor tells it apart from
    // a round that appended.
    let compacted = vec![
        hrdr_agent::Message::user("summary of what came before"),
        hrdr_agent::Message::assistant("carrying on"),
        hrdr_agent::Message::assistant("step a"),
        hrdr_agent::Message::assistant("step b"),
        hrdr_agent::Message::assistant("step c"),
    ];
    assert!(compacted.len() > grown.len());
    h.inject(round(compacted.clone()));
    h.save_drain().await;
    assert!(!journal.exists(), "a rewritten history is saved whole");
    let loaded = hrdr_app::Session::load(&cwd, &id, true).unwrap();
    assert_eq!(
        loaded.state.messages[0].content.as_deref(),
        Some("summary of what came before")
    );
    assert_eq!(loaded.state.messages.len(), compacted.len());
}

#[tokio::test]
async fn session_write_path_style_save_done_keeps_spawn_preference() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let cwd = h.app.current_cwd();
    let id = "path-style-failure";
    h.app.state_mut().id = Some(id.into());
    let path = hrdr_app::session_file_path(&cwd, id);
    std::fs::create_dir_all(&path).unwrap();
    for style in [true, false] {
        h.app.cfg.unix_style_paths = style;
        h.app
            .persist_mid_turn(&[hrdr_agent::Message::user(r"raw\message")]);
        assert!(h.app.save_in_flight);
        h.app
            .persist_mid_turn(&[hrdr_agent::Message::user(r"pending\message")]);
        assert!(h.app.pending_save.is_some());
        h.app.cfg.unix_style_paths = !style;
        h.wait_for("first failed save", |msg| {
            matches!(msg, TurnMsg::SaveDone { .. })
        })
        .await;
        assert_eq!(
            h.app.session_save_error.as_deref(),
            Some(format!("writing {}", hrdr_tools::display_path(&path, style)).as_str())
        );
        assert!(h.app.save_in_flight, "pending snapshot was promoted");
        assert!(h.app.pending_save.is_none());
        h.wait_for("pending failed save", |msg| {
            matches!(msg, TurnMsg::SaveDone { .. })
        })
        .await;
        assert_eq!(
            h.app.session_save_error.as_deref(),
            Some(format!("writing {}", hrdr_tools::display_path(&path, !style)).as_str())
        );
        assert!(!h.app.save_in_flight);
        assert_eq!(h.app.state().cwd, cwd);
        assert_eq!(
            h.app.state().messages[0].content.as_deref(),
            Some(r"pending\message")
        );
        assert!(path.is_dir());
    }
}

/// A `/resume` of a session another live instance holds open refuses to open it
/// directly, but arms an offer to open a forked copy — and pressing `f` mints
/// the copy, swaps it in as the active session, and leaves the busy original
/// untouched. Esc-style cancel (any other key) just clears the offer.
#[tokio::test]
async fn a_busy_resume_offers_a_fork_that_f_accepts() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let cwd = h.app.current_cwd();

    // A saved session that a *different* live instance holds open.
    let st = hrdr_app::SessionState {
        name: "Other".into(),
        cwd: cwd.clone(),
        model: "local://test-model".parse().unwrap(),
        messages: vec![hrdr_agent::Message::user("hello there")],
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&st, true).unwrap().unwrap();
    let busy_id = outcome.id.clone();
    // The other instance's grip on the source — keep it held for the whole test.
    let _other = outcome.open_lock.expect("first save takes the open-lock");
    let path = hrdr_app::session_file_path(&cwd, &busy_id);

    // Explicit /resume of the busy session: refuses to open, arms the fork offer.
    h.app.resume_locked_path(busy_id.clone(), &path);
    assert!(
        h.app.pending_fork.is_some(),
        "a busy /resume arms the fork offer"
    );
    // The active session is unchanged (no id yet — nothing was resumed).
    assert!(
        h.app.state().id.is_none(),
        "the busy session was not swapped in"
    );

    // Press `f`: fork the copy and swap it in.
    h.press(KeyCode::Char('f'));
    assert!(h.app.pending_fork.is_none(), "the offer was consumed");

    let new_id = h
        .app
        .state()
        .id
        .clone()
        .expect("the fork became the active session");
    assert_ne!(
        new_id, busy_id,
        "the active session is the fork, not the busy original"
    );
    assert!(
        h.app.state().name.ends_with(" (fork)"),
        "the fork carries a ' (fork)' name: {}",
        h.app.state().name
    );
    assert_eq!(
        h.app.state().messages.len(),
        1,
        "the fork copied the source's conversation"
    );

    // The busy original is untouched: still its old name, still locked.
    let src = hrdr_app::Session::load(&cwd, &busy_id, true).expect("source file intact");
    assert_eq!(src.state.name, "Other", "source not renamed by the fork");
    match hrdr_app::Session::open_path(&path, true) {
        Err(hrdr_app::OpenError::Busy { .. }) => {}
        other => panic!("source's open-lock was disturbed: {other:?}"),
    }
}

/// A non-confirming key cancels the fork offer without forking.
#[tokio::test]
async fn a_busy_resume_offer_is_cancelled_by_any_other_key() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let cwd = h.app.current_cwd();

    let st = hrdr_app::SessionState {
        name: "Other".into(),
        cwd: cwd.clone(),
        model: "local://test-model".parse().unwrap(),
        messages: vec![hrdr_agent::Message::user("hello there")],
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&st, true).unwrap().unwrap();
    let busy_id = outcome.id.clone();
    let _other = outcome.open_lock.expect("first save takes the open-lock");
    let path = hrdr_app::session_file_path(&cwd, &busy_id);

    h.app.resume_locked_path(busy_id.clone(), &path);
    assert!(h.app.pending_fork.is_some());

    // Esc cancels: the offer clears and nothing is forked or swapped in.
    h.press(KeyCode::Esc);
    assert!(h.app.pending_fork.is_none(), "Esc cleared the offer");
    assert!(h.app.state().id.is_none(), "nothing was resumed or forked");
}

/// The app's state is the session file's payload: a turn's autosave writes it
/// to disk, and loading it back yields the same transcript, usage and identity —
/// no conversion layer in between.
#[tokio::test]
async fn autosave_writes_the_state_and_it_loads_back_identically() {
    let _data_home = isolated_data_home();

    let mut h = Harness::new(vec![MockReply::TextWithReasoning {
        reasoning: "think".into(),
        text: "**done**".into(),
    }])
    .await;
    h.submit("run it").await;
    // The save is written off-thread; wait for its SaveDone so the load below
    // reads the turn's state, not the first (mint) write.
    h.save_drain().await;

    // The turn-end autosave assigned an id and wrote the file.
    let id = h
        .app
        .state()
        .id
        .clone()
        .expect("autosave assigned a session id");
    let loaded =
        hrdr_app::Session::load(&h.app.current_cwd(), &id, true).expect("session file written");

    // The transcript is rebuilt from the sibling jsonl — the fold of the agent's
    // event stream — so what persists is the model's own output: the user turn,
    // its reasoning, its reply (none of which, save the user turn, exists in
    // `messages`). Frontend chrome — the welcome Header, the per-turn Stats line,
    // "session saved as …" notices — is display-only and never written, so it does
    // NOT come back.
    //
    // Per-entry timestamps are NOT preserved: `AgentEvent`s (and so the jsonl
    // records) carry no wall-clock time, and streaming deltas coalesce, so a
    // rebuilt entry is stamped at fold time. Content is what the fold preserves.
    let saved = &loaded.state.transcript;
    let kinds: Vec<&EntryKind> = saved.iter().map(|e| &e.kind).collect();
    assert!(
        matches!(
            kinds.as_slice(),
            [EntryKind::User(u), EntryKind::Reasoning { .. }, EntryKind::Assistant(a)]
                if u == "run it" && a.contains("done")
        ),
        "the event fold — user, reasoning, reply — round-trips in order: {kinds:?}"
    );
    // None of the frontend chrome is on disk — it is not part of the event fold.
    assert!(
        !saved.iter().any(|e| matches!(
            e.kind,
            EntryKind::Notice(_) | EntryKind::Stats(_) | EntryKind::Header
        )),
        "no chrome (notice/stats/header) persisted: {kinds:?}"
    );

    // …as did the status bar's counters and the session's identity.
    assert_eq!(loaded.state.usage, h.app.state().usage);
    assert_eq!(loaded.state.model, h.app.state().model);
    assert_eq!(
        loaded.state.id.as_deref(),
        Some(id.as_str()),
        "id from the file name"
    );
    assert_eq!(loaded.state.messages.len(), 3, "system + user + assistant");
}

/// The session save runs off the UI thread: a turn's end-of-turn handling
/// returns BEFORE its save lands, and the file catches up once the save
/// task's `SaveDone` is drained.
///
/// Regression against Slice 3: `persist_mid_turn`/`autosave` used to
/// `serde_json::to_string` + atomically write the whole session on the UI
/// thread, so by the time a turn settled the file was already current. The
/// write now runs on a spawned task behind a latest-wins coalescer — the
/// turn-end code must not wait for it (that is the stall being removed), and
/// the snapshot reaches disk via the `SaveDone` the task posts.
#[tokio::test]
async fn session_save_lands_off_thread_after_the_turn() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("done".into())]).await;
    h.submit("do the thing").await;

    let id = h.app.state().id.clone().expect("the turn minted an id");
    let cwd = h.app.current_cwd();

    // The turn-end handling (submit's pump) returned without waiting for the
    // save: the last snapshot is still queued on the coalescer, not on disk.
    assert!(
        h.app.save_in_flight || h.app.pending_save.is_some(),
        "the turn settled before its save landed"
    );

    // Drain until the save's SaveDone is processed — the file is written by
    // then.
    h.save_drain().await;
    assert!(
        !h.app.save_in_flight && h.app.pending_save.is_none(),
        "the coalescer drained every queued save"
    );
    let loaded = hrdr_app::Session::load(&cwd, &id, true).expect("the save landed");
    assert!(
        loaded.state.messages.iter().any(|m| m
            .content
            .as_deref()
            .is_some_and(|c| c.contains("do the thing"))),
        "the user message reached disk"
    );
    assert!(
        loaded
            .state
            .messages
            .iter()
            .any(|m| m.content.as_deref().is_some_and(|c| c.contains("done"))),
        "the assistant reply reached disk"
    );
}

/// The shared sub-agent transcript cell starts empty (no id yet) and is
/// repointed at the session's dir once the first autosave assigns an id.
#[tokio::test]
async fn autosave_populates_the_child_transcript_dir() {
    let _data_home = isolated_data_home();

    let mut h = Harness::new(vec![MockReply::Text("done".into())]).await;
    // Before any save there is no id, so the cell stays empty.
    assert!(
        h.app.subagent_dir.lock().unwrap().is_none(),
        "cell empty until an id is assigned"
    );

    h.submit("go").await;

    let id = h
        .app
        .state()
        .id
        .clone()
        .expect("autosave assigned a session id");
    let want = hrdr_app::child_transcript_dir(&h.app.current_cwd(), &id);
    assert_eq!(
        *h.app.subagent_dir.lock().unwrap(),
        Some(want),
        "cell points at the session's sub-agent dir after autosave"
    );

    // `/clear` detaches the session, so the cell must be reset too — otherwise
    // the next session's early sub-agents would misfile into this dir.
    h.app.clear_all();
    assert!(
        h.app.subagent_dir.lock().unwrap().is_none(),
        "clear_all resets the sub-agent transcript cell"
    );
}

/// The session id — and so the sub-agent transcript dir — must exist before the
/// turn's first tool batch runs, not after it.
///
/// The id used to be assigned only when the agent emitted its first `History`
/// event, which lands *after* that round's tools have already executed. A
/// brand-new session's first delegated `task` therefore spawned with an empty dir
/// cell and its transcript was silently dropped — exactly the crash the
/// transcript exists to survive.
#[tokio::test]
async fn the_first_turn_reserves_the_session_id_before_any_tool_can_run() {
    let _data_home = isolated_data_home();

    let mut h = Harness::new(vec![MockReply::Text("done".into())]).await;
    assert!(h.app.state().id.is_none(), "a fresh session has no id");
    assert!(h.app.subagent_dir.lock().unwrap().is_none());

    // Send the message but do NOT pump: the turn has been launched and nothing
    // the agent produces has been processed yet — the same instant a first-round
    // `task` tool call would spawn its sub-agent.
    h.type_str("go");
    h.press(KeyCode::Enter);

    let id = h
        .app
        .state()
        .id
        .clone()
        .expect("the id is reserved at turn start, before the agent runs");
    assert_eq!(
        *h.app.subagent_dir.lock().unwrap(),
        Some(hrdr_app::child_transcript_dir(&h.app.current_cwd(), &id)),
        "a sub-agent spawned in the first round already has somewhere to write"
    );

    h.pump().await;
    assert_eq!(
        h.app.state().id.as_deref(),
        Some(id.as_str()),
        "id is stable"
    );
}

/// A new session opens with the banner: an animated logo on the left and the
/// session's details (model, provider, cwd) on the right, all inside one block.
#[tokio::test]
async fn a_new_session_opens_with_the_header_banner() {
    let mut h = Harness::new(vec![]).await;
    assert!(
        matches!(h.app.transcript()[0].kind, EntryKind::Header),
        "the header is the transcript's first entry"
    );

    // The harness runs in a temp dir, and macOS hands out long `/var/folders/…`
    // paths that push the cwd's value onto a wrapped row of its own — which the
    // column check below can't read. Pin it short so the row stays one line.
    h.app.dir = "/w".into();

    let mut term = Terminal::new(TestBackend::new(64, 32)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());

    assert!(
        screen.contains("███████ ██████"),
        "logo art rendered:\n{screen}"
    );
    assert!(
        screen.contains("model    test-model"),
        "model shown:\n{screen}"
    );
    assert!(screen.contains("provider"), "provider shown:\n{screen}");
    assert!(screen.contains("cwd"), "cwd shown:\n{screen}");
    assert!(
        screen.contains(concat!("version  ", env!("CARGO_PKG_VERSION"))),
        "version shown:\n{screen}"
    );

    // Every detail value starts at the same screen column — the version's too.
    //
    // Regression: the version rendered as a `hrdr v0.2.8` title rather than a
    // `key value` row, so its value sat several columns left of the others.
    let value_col = |key: &str| -> usize {
        let line = screen
            .lines()
            .find(|l| l.contains(key))
            .unwrap_or_else(|| panic!("no {key} row in:\n{screen}"));
        let after = &line[line.find(key).unwrap() + key.len()..];
        // Screen column of the value's first non-space character.
        line.chars().count() - after.trim_start().chars().count()
    };
    let cols: Vec<usize> = ["version", "model", "provider", "cwd"]
        .iter()
        .map(|k| value_col(k))
        .collect();
    assert!(
        cols.iter().all(|c| *c == cols[0]),
        "detail values are not aligned (value columns {cols:?}):\n{screen}"
    );
}

/// The logo animation advances with the wall clock.
///
/// Regression: `hjkl_splash` reads its clock from an anchor, and rebuilding the
/// `Splash` per frame with `Instant::now()` pins the tick at 0 — the art would
/// render, but the highlight would never move.
#[tokio::test]
async fn the_header_logo_animates_across_frames() {
    let mut h = Harness::new(vec![]).await;
    let render = |app: &mut App| {
        let mut term = Terminal::new(TestBackend::new(64, 32)).unwrap();
        term.draw(|f| ui::draw(f, app)).unwrap();
        let buf = term.backend().buffer();
        // The animation shows up as per-cell foreground colors over the art.
        (0..32u16)
            .flat_map(|y| (0..30u16).map(move |x| (x, y)))
            .map(|(x, y)| buf.cell(Position::new(x, y)).unwrap().fg)
            .collect::<Vec<_>>()
    };

    let first = render(&mut h.app);
    // Longer than the splash's default 120ms tick period.
    tokio::time::sleep(std::time::Duration::from_millis(260)).await;
    let later = render(&mut h.app);
    assert_ne!(first, later, "the trail did not move between frames");
}

/// `/clear` starts a new session, so it opens with the banner again.
#[tokio::test]
async fn clearing_reseeds_the_header() {
    let mut h = Harness::new(vec![]).await;
    h.submit("hi").await;
    h.app.clear_all();
    assert!(
        matches!(h.app.transcript()[0].kind, EntryKind::Header),
        "a cleared transcript opens with the header again"
    );
    assert_eq!(
        h.app
            .transcript()
            .iter()
            .filter(|e| matches!(e.kind, EntryKind::Header))
            .count(),
        1,
        "exactly one header"
    );
}

/// The header survives a save/resume like any other entry, and shows the
/// *current* model rather than the one recorded when it was written — it stores
/// no data of its own.
#[tokio::test]
async fn the_header_persists_and_shows_live_details() {
    let entry = Entry::header();
    let json = serde_json::to_string(&entry).unwrap();
    assert!(json.contains(r#""kind":"header""#), "{json}");
    // Times persist as whole unix seconds.
    let back: Entry = serde_json::from_str(&json).unwrap();
    assert_eq!(back.kind, entry.kind, "round-trips");
    assert_eq!(back.time.as_second(), entry.time.as_second());

    let mut h = Harness::new(vec![]).await;
    h.app.state_mut().usage.context_window = Some(u32::MAX);
    let state = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: "local://restored-model".parse().unwrap(),
        messages: vec![hrdr_agent::Message::system("sys")],
        transcript: vec![Entry::header()],
        usage: hrdr_app::SessionUsage {
            context_window: Some(u32::MAX),
            ..Default::default()
        },
        ..Default::default()
    };
    h.app
        .apply_session("s".to_string(), hrdr_app::Session::new(state));
    // The chrome follows the agent, never leads it: let the repoint land.
    h.settle_switch().await;
    // `apply_session` reports the endpoint move as a toast, which renders over
    // the header's details column — drop it so the details are visible.
    h.app.toasts = hjkl_holler::HollerBus::new();

    let mut term = Terminal::new(TestBackend::new(64, 32)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("model    restored-model"),
        "details read live session state:\n{screen}"
    );
}

/// A viewport too narrow for both columns drops the details rather than
/// overflowing the block (or panicking).
#[tokio::test]
async fn a_narrow_viewport_drops_the_header_details() {
    let mut h = Harness::new(vec![]).await;
    // Too narrow for both columns. The wrapped welcome text pushes the header
    // off the top, so draw once to measure, scroll to the top, then draw again.
    let mut term = Terminal::new(TestBackend::new(30, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());

    assert!(
        screen.contains("█████"),
        "the logo still renders:\n{screen}"
    );
    assert!(!screen.contains("model  "), "details dropped:\n{screen}");
}

/// Model precedence without an explicit CLI `--model` (`explicit_model = false`):
/// **the session > env > config**.
///
/// `$HRDR_MODEL` / `config.toml` name the identity a **new** session starts on —
/// the default, not a pin. A session that already carries one (it was resumed, or
/// `/model` picked it) keeps it: the provider and the model are part of the
/// conversation, and resuming it brings BOTH back — identity and endpoint
/// together, not one half each. (An explicit CLI `--model` still takes precedence
/// on startup `auto_resume`; see
/// `auto_resume_with_explicit_model_keeps_the_cli_model_while_resuming_messages`.)
#[tokio::test]
async fn a_resumed_session_keeps_its_own_model_over_a_launch_flag() {
    for explicit_resume in [false, true] {
        let mut h = Harness::with_offline_zen(vec![]).await;
        h.app.state_mut().usage.context_window = Some(u32::MAX);
        // As if `$HRDR_MODEL` or `config.toml` set the default (`explicit_model = false`).
        h.app.state_mut().model = "chatgpt://gpt-5.5".parse().unwrap();

        let saved = hrdr_app::SessionState {
            cwd: h.app.current_cwd(),
            model: "zen://kimi-k2".parse().unwrap(),
            base_url: "https://saved.example/v1".into(),
            messages: vec![hrdr_agent::Message::system("sys")],
            transcript: vec![Entry::user("earlier")],
            usage: hrdr_app::SessionUsage {
                context_window: Some(u32::MAX),
                ..Default::default()
            },
            ..Default::default()
        };
        if explicit_resume {
            h.app
                .apply_session("old".to_string(), hrdr_app::Session::new(saved));
        } else {
            h.app.auto_resume_state(saved, "old".to_string());
        }
        // The chrome follows the agent, never leads it: let the repoint land.
        h.settle_switch().await;
        h.app.sync_panes();

        assert_eq!(
            h.app.state().model.to_string(),
            "zen://kimi-k2",
            "the session's identity wins, whole (explicit_resume={explicit_resume})"
        );
        // …and the agent — the thing doing the talking — went with it.
        let (provider, endpoint) = {
            let a = h.app.agent.lock().await;
            (a.provider_name().to_string(), a.endpoint_base_url())
        };
        assert_eq!(provider, "zen", "the agent is on the session's provider");
        assert_eq!(
            endpoint, OFFLINE_ENDPOINT,
            "pointed at that provider's endpoint, not the launch one"
        );
        assert_eq!(
            h.app.state().base_url,
            endpoint,
            "and the bar names the endpoint the agent is actually talking to"
        );
        // The conversation itself came back too.
        assert!(
            h.app
                .transcript()
                .iter()
                .any(|e| matches!(&e.kind, EntryKind::User(t) if t == "earlier")),
            "the saved transcript is restored"
        );
    }
}

/// The other half of the same rule: what `/model` picked is what a later resume
/// restores — a pick is the session's identity, and config/`$HRDR_MODEL` is only
/// the default for a session that hasn't got one (`explicit_model = false`).
#[tokio::test]
async fn a_model_pick_is_what_a_later_resume_restores() {
    // A pick is REMEMBERED (`apply_choice` → `record_last_model`), so it writes the
    // interactive last-used store — keep it away from the developer's real one.
    let _data_home = isolated_data_home();
    let mut h = Harness::with_offline_zen(vec![]).await;
    h.app
        .apply_model_choice_for_test("zen", "kimi-k2", Some(200_000));
    h.settle_switch().await;
    h.app.sync_panes();
    assert_eq!(
        h.app.state().model.to_string(),
        "zen://kimi-k2",
        "the pick is the session's identity"
    );

    // What the autosave writes: the identity in force, as picked.
    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: h.app.state().model.clone(),
        messages: vec![hrdr_agent::Message::system("sys")],
        ..Default::default()
    };

    // A LATER process, with a different config/`$HRDR_MODEL` default (`explicit_model = false`), resumes it.
    let mut h2 = Harness::with_offline_zen(vec![]).await;
    h2.app.state_mut().model = "chatgpt://gpt-5.5".parse().unwrap();
    h2.app.auto_resume_state(saved, "old".to_string());
    h2.settle_switch().await;
    h2.app.sync_panes();
    assert_eq!(
        h2.app.state().model.to_string(),
        "zen://kimi-k2",
        "the pick came back — config/$HRDR_MODEL is a new session's default, not a pin"
    );
}

/// Startup `auto_resume` without an explicit CLI `--model` keeps the existing
/// behaviour: the resumed session's saved model and provider take over.
#[tokio::test]
async fn auto_resume_without_explicit_model_adopts_the_resumed_sessions_saved_model() {
    let cwd = tempfile::tempdir().unwrap();
    let mut config = hrdr_agent::AgentConfig {
        cwd: cwd.path().to_path_buf(),
        model: "agy://gemini-4-neon-high".parse().unwrap(),
        ..Default::default()
    };
    config.providers.insert(
        "agy".to_string(),
        hrdr_agent::ProviderConfig {
            kind: Some(hrdr_agent::ProviderProtocol::Acp),
            command: Some("nonexistent-fake-agy-binary".to_string()),
            args: vec!["acp".to_string()],
            ..Default::default()
        },
    );
    offline_zen(&mut config);
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        ..Default::default()
    };
    let mut app = App::new_with_explicit_model(config, ui, TEST_LOGO, false).unwrap();

    let saved = hrdr_app::SessionState {
        cwd: app.current_cwd(),
        model: "zen://kimi-k2".parse().unwrap(),
        base_url: "https://saved.example/v1".into(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("earlier question"),
            hrdr_agent::Message::assistant("earlier answer"),
        ],
        transcript: vec![Entry::user("earlier question")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(131_072),
            ..Default::default()
        },
        ..Default::default()
    };

    app.auto_resume_state(saved, "saved-default".to_string());
    // Wait for the async provider switch task to post `TurnMsg::Identity`.
    while let Some(msg) = app.rx.as_mut().unwrap().recv().await {
        let done = matches!(msg, TurnMsg::Identity(..));
        app.on_turn_msg(msg);
        if done {
            break;
        }
    }
    app.sync_panes();

    assert_eq!(
        app.state().model.to_string(),
        "zen://kimi-k2",
        "auto_resume without --model adopts the resumed session's saved model"
    );
    let (provider, model, msg_count) = {
        let a = app.agent.lock().await;
        (
            a.provider_name().to_string(),
            a.model_name(),
            a.messages_owned().len(),
        )
    };
    assert_eq!(provider, "zen");
    assert_eq!(model, "kimi-k2");
    assert_eq!(msg_count, 3);
}

/// Startup `auto_resume` with an explicit CLI `--model` (including ACP models
/// such as `agy://gemini-4-neon-high`) resumes the session's messages and
/// transcript while preserving the CLI-specified model, context window, and
/// status bar chrome. Manual `/resume` still adopts the selected session's
/// saved model.
#[tokio::test]
async fn auto_resume_with_explicit_model_keeps_the_cli_model_while_resuming_messages() {
    let cwd = tempfile::tempdir().unwrap();
    let mut config = hrdr_agent::AgentConfig {
        cwd: cwd.path().to_path_buf(),
        model: "agy://gemini-4-neon-high".parse().unwrap(),
        context_window: Some(524_288),
        ..Default::default()
    };
    config.providers.insert(
        "agy".to_string(),
        hrdr_agent::ProviderConfig {
            kind: Some(hrdr_agent::ProviderProtocol::Acp),
            command: Some("nonexistent-fake-agy-binary".to_string()),
            args: vec!["acp".to_string()],
            ..Default::default()
        },
    );
    offline_zen(&mut config);
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        ..Default::default()
    };
    let mut app = App::new_with_explicit_model(config, ui, TEST_LOGO, true).unwrap();

    let saved = hrdr_app::SessionState {
        cwd: app.current_cwd(),
        model: "deepseek://deepseek-v4-flash".parse().unwrap(),
        base_url: "https://api.deepseek.com/v1".into(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("earlier question"),
            hrdr_agent::Message::assistant("earlier answer"),
        ],
        transcript: vec![Entry::user("earlier question")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(131_072),
            ..Default::default()
        },
        ..Default::default()
    };

    app.auto_resume_state(saved, "deepseek-prev".to_string());
    app.sync_panes();

    assert_eq!(
        app.state().model.to_string(),
        "agy://gemini-4-neon-high",
        "explicit --model wins over the auto-resumed session's saved model"
    );
    assert_eq!(
        app.state().usage.context_window,
        Some(524_288),
        "preserved CLI model keeps its own context window rather than deepseek's"
    );
    let (provider, model, messages) = {
        let a = app.agent.lock().await;
        (
            a.provider_name().to_string(),
            a.model_name(),
            a.messages_owned(),
        )
    };
    assert_eq!(provider, "agy", "agent stays on the CLI ACP provider");
    assert_eq!(
        model, "gemini-4-neon-high",
        "agent stays on the CLI ACP model"
    );
    assert_eq!(messages.len(), 3, "resumed session's messages are loaded");
    assert_eq!(messages[1].content.as_deref(), Some("earlier question"));
    assert_eq!(messages[2].content.as_deref(), Some("earlier answer"));
    assert!(
        app.transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t == "earlier question")),
        "resumed session's transcript is restored"
    );
    let chrome = app.registry.with(|v| {
        v.iter()
            .find(|e| e.key == hrdr_agent::MAIN_KEY)
            .map(|e| (e.provider.clone(), e.model.clone(), e.usage.context_window))
    });
    assert_eq!(
        chrome,
        Some((
            Some("agy".to_string()),
            "gemini-4-neon-high".to_string(),
            Some(524_288),
        )),
        "status bar chrome reflects the preserved CLI model"
    );

    // Manual `/resume` still adopts the explicitly selected session's model,
    // even when the process was launched with `--model`.
    let manual = hrdr_app::SessionState {
        cwd: app.current_cwd(),
        model: "zen://kimi-k2".parse().unwrap(),
        base_url: "https://saved.example/v1".into(),
        messages: vec![hrdr_agent::Message::system("sys")],
        transcript: vec![Entry::user("manual pick")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(200_000),
            ..Default::default()
        },
        ..Default::default()
    };
    app.apply_session("manual".to_string(), hrdr_app::Session::new(manual));
    while let Some(msg) = app.rx.as_mut().unwrap().recv().await {
        let done = matches!(msg, TurnMsg::Identity(..));
        app.on_turn_msg(msg);
        if done {
            break;
        }
    }
    app.sync_panes();
    assert_eq!(
        app.state().model.to_string(),
        "zen://kimi-k2",
        "manual /resume still adopts the selected session's saved model"
    );
}

/// An attachment whose stored bytes are gone is dropped on resume — and the user
/// is TOLD, by name and by reason. Dropping it silently would leave the message's
/// own "--- Attached files ---" block naming an image the model cannot see, which
/// is worse than never having attached it.
#[tokio::test]
async fn a_resume_reports_an_attachment_it_could_not_restore() {
    let mut h = Harness::new(vec![]).await;
    let mut saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        messages: vec![hrdr_agent::Message::user(
            "what is this\n\n--- Attached files ---\nImage 1: gone.png\n",
        )],
        ..Default::default()
    };
    // What `Session::load_path` hands over when a blob could not be read back.
    saved.attachment_losses = vec![hrdr_agent::AttachmentLoss {
        filename: "gone.png".into(),
        reason: hrdr_agent::AttachmentLossReason::Missing,
    }];

    h.app.auto_resume_state(saved, "old".to_string());

    assert!(
        h.app.toasts.history().any(|t| {
            t.body.contains("attachment not restored")
                && t.body.contains("gone.png")
                && t.body.contains("its stored copy is missing")
        }),
        "the loss reaches the user, naming the file and why: {:?}",
        h.app
            .toasts
            .history()
            .map(|t| t.body.clone())
            .collect::<Vec<_>>()
    );
}

/// A session whose provider isn't usable HERE (unknown, or its key is gone) is the one
/// case a resume cannot honour: the agent stays where it is — talking to an endpoint
/// that works — and says so. It never silently sends the conversation somewhere it
/// cannot go.
#[tokio::test]
async fn a_session_on_an_unusable_provider_stays_put_and_says_so() {
    let mut h = Harness::new(vec![]).await;
    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: "nowhere://ghost".parse().unwrap(),
        messages: vec![hrdr_agent::Message::system("sys")],
        ..Default::default()
    };
    h.app.auto_resume_state(saved, "old".to_string());

    assert!(
        h.app.toasts.history().any(
            |t| t.body.contains("this session ran on provider 'nowhere'")
                && t.body.contains("staying on the current endpoint")
        ),
        "the failure is reported via the toast stack"
    );
    let provider = h.app.agent.lock().await.provider_name().to_string();
    assert_eq!(provider, "local", "the agent did not move");
}

/// A pre-`provider://model` session file names a model and NO provider. "This model"
/// means: on the provider in force — which, at a resume, is still the launch identity's.
#[tokio::test]
async fn a_legacy_session_lands_its_model_on_the_provider_in_force() {
    let mut h = Harness::with_offline_zen(vec![]).await;
    // As if `hrdr --model zen://kimi-k2` — the provider in force at the resume.
    h.app.state_mut().model = "zen://kimi-k2".parse().unwrap();

    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: "local://legacy-model".parse().unwrap(),
        provider_unset: true,
        messages: vec![hrdr_agent::Message::system("sys")],
        ..Default::default()
    };
    h.app.auto_resume_state(saved, "old".to_string());
    h.settle_switch().await;
    h.app.sync_panes();

    assert_eq!(
        h.app.state().model.to_string(),
        "zen://legacy-model",
        "the session's model, on the provider in force"
    );
}

/// A conversation's **provider is part of the conversation**: resuming one repoints
/// the agent to it, so the agent is talking to the provider the status bar names.
///
/// Regression: resume adopted the session's model name and provider label into the
/// display and told the agent only the model, leaving it pointed at the endpoint the
/// process launched with. A session saved on zen, resumed in a process whose config
/// defaults to OpenAI, showed `zen/deepseek-…` on the bar and sent the request to
/// api.openai.com — where that model does not exist and there is no key. The bar
/// said one thing; the socket did another.
#[tokio::test]
async fn resuming_a_session_repoints_the_agent_to_its_provider() {
    let mut h = Harness::with_offline_zen(vec![]).await;
    h.app.state_mut().usage.context_window = Some(u32::MAX);

    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: "zen://deepseek-v4-flash".parse().unwrap(),
        messages: vec![hrdr_agent::Message::system("sys")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(u32::MAX),
            ..Default::default()
        },
        ..Default::default()
    };
    h.app.auto_resume_state(saved, "old".to_string());
    // The switch takes the agent lock, so it lands on its own task.
    for _ in 0..20 {
        if h.app
            .agent
            .try_lock()
            .is_ok_and(|a| a.provider_name() == "zen")
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // The agent itself — not a display copy — is on the session's provider and
    // model. It publishes its own chrome, so what the bar reads is what it is
    // pointed at, and the two cannot disagree.
    let (model, provider, base_url) = {
        let a = h.app.agent.lock().await;
        (
            a.model_name(),
            a.provider_name().to_string(),
            a.endpoint_base_url(),
        )
    };
    assert_eq!(
        model, "deepseek-v4-flash",
        "the agent runs the session's model"
    );
    assert_eq!(provider, "zen", "and is on the session's provider");
    assert_eq!(
        base_url, OFFLINE_ENDPOINT,
        "and is pointed at that provider's endpoint, not the one it launched on"
    );

    h.app.sync_panes();
    assert_eq!(
        h.app.state().model.to_string(),
        "zen://deepseek-v4-flash",
        "the bar names the identity the agent is actually talking to"
    );
}

#[tokio::test]
async fn resumed_history_is_never_compacted_by_the_launch_provider() {
    let mut h =
        Harness::with_offline_zen(vec![MockReply::Text("must not be requested".into())]).await;
    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: "zen://pro".parse().unwrap(),
        messages: vec![
            hrdr_agent::Message::system("saved system"),
            hrdr_agent::Message::user("b".repeat(200_000)),
            hrdr_agent::Message::assistant("resumed provider B answer"),
        ],
        usage: hrdr_app::SessionUsage {
            context_window: Some(1),
            ..Default::default()
        },
        ..Default::default()
    };

    h.app.auto_resume_state(saved, "provider-b".to_string());
    h.settle_switch().await;

    assert_eq!(h._mock.request_count(), 0, "provider A received no request");
    assert_eq!(
        h.app.agent.lock().await.model_ref().to_string(),
        "zen://pro"
    );
}

#[tokio::test]
async fn resumed_different_unknown_identity_clears_the_outgoing_context_window() {
    let mock = MockServer::start(vec![]).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = AgentConfig {
        base_url: mock.base_url.clone(),
        model: "local://test-model".parse().unwrap(),
        cwd: tmp.path().to_path_buf(),
        context_window: Some(1_000_000),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    config.providers.insert(
        "unknown-window".to_string(),
        hrdr_agent::ProviderConfig {
            base_url: "http://127.0.0.1:1/v1".to_string(),
            remote: Some(false),
            ..Default::default()
        },
    );
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        ..Default::default()
    };
    let mut app = App::new(config, ui, TEST_LOGO).unwrap();
    let rx = app.rx.take().expect("fresh app has its receiver");
    let mut h = Harness {
        app,
        rx,
        _mock: mock,
        _tmp: tmp,
    };
    assert_eq!(
        h.app
            .registry
            .usage(hrdr_agent::MAIN_KEY)
            .unwrap()
            .context_window,
        Some(1_000_000)
    );
    h.app.agent.lock().await.set_context_window(None);
    assert_eq!(
        h.app
            .registry
            .usage(hrdr_agent::MAIN_KEY)
            .unwrap()
            .context_window,
        None,
        "the agent clears its live registry projection"
    );
    h.app.agent.lock().await.set_context_window(Some(1_000_000));

    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: "unknown-window://never-catalogued-model".parse().unwrap(),
        messages: vec![hrdr_agent::Message::system("saved system")],
        usage: hrdr_app::SessionUsage {
            context_window: None,
            ..Default::default()
        },
        ..Default::default()
    };
    h.app.auto_resume_state(saved, "unknown-window".to_string());
    h.settle_switch().await;
    h.app.sync_panes();

    assert_eq!(h.app.agent.lock().await.context_window(), None);
    assert_eq!(
        h.app
            .registry
            .usage(hrdr_agent::MAIN_KEY)
            .unwrap()
            .context_window,
        None
    );
    assert_eq!(h.app.state().usage.context_window, None);
}

#[tokio::test]
async fn resumed_session_normalizes_the_goal_and_crons_before_adoption() {
    let mut h = Harness::new(vec![]).await;
    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        messages: vec![hrdr_agent::Message::system("saved system")],
        goal: Some(hrdr_agent::Goal {
            status: hrdr_agent::GoalStatus::Paused,
            content: " \u{1b}finish\r\n\tthe 日本語 audit\u{85} ".to_string(),
        }),
        crons: vec![
            hrdr_agent::Cron {
                id: 9,
                schedule: "not a cron".to_string(),
                content: " \u{1b}review\r\n\tthe 日本語 release\u{85} ".to_string(),
            },
            hrdr_agent::Cron {
                id: 10,
                schedule: "0 0 1 1 *".to_string(),
                content: "\u{1b}\r\u{1}\u{85}\u{9f}".to_string(),
            },
        ],
        ..Default::default()
    };

    h.app
        .auto_resume_state(saved, "normalized-content".to_string());

    {
        let state = h.app.state();
        let goal = state.goal.as_ref().expect("the goal is kept");
        assert_eq!(goal.status, hrdr_agent::GoalStatus::Paused);
        assert_eq!(goal.content, "finish\n\tthe 日本語 audit");
        assert_eq!(state.crons.len(), 1);
        assert_eq!(state.crons[0].id, 9);
        assert_eq!(state.crons[0].schedule, "not a cron");
        assert_eq!(state.crons[0].content, "review\n\tthe 日本語 release");
    }

    let goal = h.app.goal.lock().unwrap().clone();
    assert_eq!(
        goal.map(|g| g.content).as_deref(),
        Some("finish\n\tthe 日本語 audit"),
        "the normalized goal is shared"
    );
    let crons = h.app.crons.lock().unwrap();
    assert_eq!(crons.len(), 1, "only normalized crons are armed/shared");
    assert_eq!(crons[0].content, "review\n\tthe 日本語 release");
}

/// A saved goal with nothing left once normalized is dropped on resume rather
/// than adopted as an empty goal.
#[tokio::test]
async fn a_resumed_goal_with_no_content_left_is_dropped() {
    let mut h = Harness::new(vec![]).await;
    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        messages: vec![hrdr_agent::Message::system("saved system")],
        goal: Some(hrdr_agent::Goal::new(
            "\u{1b}\r\u{1}\u{85}\u{9f}".to_string(),
        )),
        ..Default::default()
    };

    h.app.auto_resume_state(saved, "empty-goal".to_string());

    assert_eq!(h.app.state().goal, None);
    assert_eq!(*h.app.goal.lock().unwrap(), None);
}

/// A resume onto a model whose window nothing derives — no configured window, no
/// catalog entry, an endpoint that does not answer — keeps the window its session
/// saved, on the pane and on the agent.
#[tokio::test]
async fn resumed_different_identity_falls_back_to_its_saved_window_when_none_derives() {
    let mut h = Harness::with_offline_zen(vec![]).await;
    h.app.state_mut().usage.context_window = Some(1_000_000);
    h.app.agent.lock().await.set_context_window(Some(1_000_000));
    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: "zen://pro".parse().unwrap(),
        messages: vec![hrdr_agent::Message::system("saved system")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(4_096),
            ..Default::default()
        },
        ..Default::default()
    };

    h.app
        .auto_resume_state(saved, "small-provider-b".to_string());
    h.settle_switch().await;
    h.app.sync_panes();

    assert_eq!(h.app.state().usage.context_window, Some(4_096));
    assert_eq!(h.app.agent.lock().await.context_window(), Some(4_096));
}

/// The same rule with the launch identity coming from the config file (or a provider
/// preset's default) instead of a flag: a resumed session outranks it too.
#[tokio::test]
async fn a_config_default_yields_to_the_session_as_well() {
    for explicit_resume in [false, true] {
        let mut h = Harness::with_offline_zen(vec![]).await;
        h.app.state_mut().model = "local://from-config".parse().unwrap();

        let saved = hrdr_app::SessionState {
            cwd: h.app.current_cwd(),
            model: "zen://pro".parse().unwrap(),
            messages: vec![hrdr_agent::Message::system("sys")],
            ..Default::default()
        };
        if explicit_resume {
            h.app
                .apply_session("old".to_string(), hrdr_app::Session::new(saved));
        } else {
            h.app.auto_resume_state(saved, "old".to_string());
        }

        assert_eq!(
            h.app.state().model.to_string(),
            "zen://pro",
            "session beats config, whole (explicit_resume={explicit_resume})"
        );
    }
}

/// Session chrome — the welcome banner, "resumed session …", "session saved
/// as …" — is regenerated on every launch and every resume, so it is never
/// persisted.
///
/// Regression: notices were saved with the transcript, so each resume restored
/// the previous run's notices *and* appended a fresh one. Ten resumes, ten
/// stacked "resumed session" lines.
#[tokio::test]
async fn resume_notices_do_not_accumulate() {
    let _data_home = isolated_data_home();

    let mut h = Harness::new(vec![MockReply::Text("ok".into())]).await;
    h.submit("hi").await;
    // The save is written off-thread; the first load below must see the
    // turn's save (the mint alone filed the session under the pre-sync cwd).
    h.save_drain().await;
    let id = h.app.state().id.clone().expect("session saved");
    let cwd = h.app.current_cwd();

    let notices = |app: &App| {
        app.transcript()
            .iter()
            .filter(|e| matches!(e.kind, EntryKind::Notice(_)))
            .count()
    };
    let saved_notices = |id: &str, cwd: &str| {
        hrdr_app::Session::load(cwd, id, true)
            .unwrap()
            .state
            .transcript
            .iter()
            .filter(|e| matches!(e.kind, EntryKind::Notice(_)))
            .count()
    };
    assert_eq!(saved_notices(&id, &cwd), 0, "no chrome written");

    // Resume the session repeatedly, autosaving each time as a real run would.
    for round in 1..=3 {
        let session = hrdr_app::Session::load(&cwd, &id, true).unwrap();
        h.app.apply_session(id.clone(), session);
        h.app.autosave();
        // The resume's autosave is written off-thread; wait for it before
        // reading the file back.
        h.save_drain().await;

        assert_eq!(
            saved_notices(&id, &cwd),
            0,
            "round {round}: chrome must never reach disk"
        );
        // The live transcript shows this resume's notices, not a pile of them.
        assert!(
            notices(&h.app) <= 3,
            "round {round}: {} notices on screen — they are accumulating",
            notices(&h.app)
        );
    }

    // The conversation itself is untouched by all that resuming.
    let user_msgs = h
        .app
        .transcript()
        .iter()
        .filter(|e| matches!(&e.kind, EntryKind::User(t) if t == "hi"))
        .count();
    assert_eq!(user_msgs, 1, "the conversation is not duplicated");
}

/// `/clear` (and its aliases `/new`, `/reset`) take an optional name for the
/// fresh session, so it saves under that name instead of the auto-derived one
/// (the directory's basename by default; this test pins `msg` to name from the
/// first message).
#[tokio::test]
async fn clear_and_new_take_a_session_name() {
    let _data_home = isolated_data_home();

    let mut h = Harness::new(vec![
        MockReply::Text("ok".into()),
        MockReply::Text("ok".into()),
    ])
    .await;
    // This test contrasts a name taken from the first message with `/clear` and
    // `/new`, so pin that policy (the shipped default names from the directory).
    h.app.cfg.session_naming = hrdr_agent::SessionNaming::Msg;
    h.submit("first message").await;
    assert_eq!(
        h.app.state().name,
        "first message",
        "name derived from the message"
    );

    // Bare `/clear` starts an unnamed session.
    h.type_str("/clear");
    h.press(KeyCode::Enter);
    assert!(h.app.state().name.is_empty(), "no name yet");
    assert!(
        h.app.state().id.is_none(),
        "detached from the old session file"
    );

    // `/new <name>` — the alias — names it up front.
    h.type_str("/new Project X");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.state().name, "Project X");
    assert!(
        h.app.state().id.is_none(),
        "id assigned on first save, not now"
    );

    // The next turn's autosave writes it under that name, slugified.
    h.submit("second message").await;
    assert_eq!(
        h.app.state().name,
        "Project X",
        "the name survives the turn"
    );
    assert_eq!(
        h.app.state().id.as_deref(),
        Some("project-x"),
        "file id from the name"
    );
    let cwd = h.app.current_cwd();
    assert_eq!(
        hrdr_app::Session::load(&cwd, "project-x", true)
            .unwrap()
            .state
            .name,
        "Project X",
        "the named session is on disk"
    );
}

/// A thinking block is just the thought: no `⠹ Thinking` spinner, no
/// `Thought: 1.2s` footer. The dimmer text already says whose voice it is, and
/// the loader above the input says a turn is running.
///
/// The elapsed time is still recorded on the entry — it's the only trace of how
/// long the model thought — it simply isn't drawn.
#[tokio::test]
async fn a_thinking_block_renders_no_label() {
    let mut h = Harness::new(vec![MockReply::TextWithReasoning {
        reasoning: "let me think".into(),
        text: "done".into(),
    }])
    .await;
    h.app.thinking = true; // this test renders the thought in full
    h.submit("go").await;

    let reasoning = h
        .app
        .transcript()
        .iter()
        .find_map(|e| match &e.kind {
            EntryKind::Reasoning { text, took_ms } => Some((text.clone(), *took_ms)),
            _ => None,
        })
        .expect("a reasoning entry");
    assert_eq!(reasoning.0, "let me think", "the thought, and nothing else");
    assert!(reasoning.1.is_some(), "the elapsed time is still recorded");

    // Neither label is on screen — while streaming, nor once finished.
    let mut term = Terminal::new(TestBackend::new(50, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("let me think"),
        "the thought renders:\n{screen}"
    );
    assert!(!screen.contains("Thought"), "a footer survived:\n{screen}");

    // Streaming shows no spinner label either.
    let mut h2 = Harness::new(vec![]).await;
    h2.app.thinking = true; // this half renders the thought too
    h2.app
        .transcript_mut()
        .push(Entry::reasoning("streaming thoughts"));
    h2.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    let mut term = Terminal::new(TestBackend::new(50, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h2.app)).unwrap();
    h2.app.scroll_offset = h2.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h2.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(screen.contains("streaming thoughts"), "{screen}");
    assert!(
        !screen.contains("Thinking"),
        "a spinner label survived:\n{screen}"
    );
}

/// A whitespace-only thinking block renders nothing either — no lone
/// `Thought: …` label over blank padding.
#[tokio::test]
async fn an_empty_thinking_block_renders_nothing() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("go"));
    h.app.push_entry(Entry::reasoning("   \n"));

    let mut term = Terminal::new(TestBackend::new(40, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(!screen.contains("Thought"), "{screen}");
}

/// An empty text delta must not open an assistant entry in the first place.
#[tokio::test]
async fn an_empty_text_delta_opens_no_entry() {
    let mut h = Harness::new(vec![]).await;
    let before = h.app.transcript().len();
    h.inject(hrdr_agent::AgentEvent::Text(String::new()));
    assert_eq!(
        h.app.transcript().len(),
        before,
        "an empty delta created a transcript entry"
    );
}

/// The click rect for a tool block is derived from where it lands on screen,
/// which the group chunk build must keep accurate. A lone tool call is its own
/// group of one: collapsed, the hit rect covers the summary row that heads it;
/// after a click expands it, the same rect covers the tool's own header inside
/// the summary section.
#[tokio::test]
async fn a_lone_tool_block_hit_rect_tracks_its_header() {
    let long_output: String = (0..12).map(|i| format!("line {i}\n")).collect();
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("go"));
    h.app.push_entry(Entry::reasoning("thinking"));
    h.app.push_entry(Entry::assistant("")); // borrows its label from the thought
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "c1".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: long_output,
        ok: true,
        done: true,
    }));

    let mut term = Terminal::new(TestBackend::new(40, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    // Collapsed: the recorded hit rect must cover the row the summary renders on.
    let buf = term.backend().buffer();
    let summary_y = (0..30)
        .find(|&y| {
            (0..39)
                .filter_map(|x| {
                    buf.cell(Position::new(x, y))
                        .map(|c| c.symbol().to_string())
                })
                .collect::<String>()
                .contains("ran 1 command")
        })
        .expect("tool summary rendered");
    let (rect, _) = h
        .app
        .tool_hits
        .iter()
        .copied()
        .find(|(r, _)| r.contains(2, summary_y))
        .expect("a tool hit rect on the summary");
    assert!(
        rect.contains(2, summary_y),
        "the tool hit rect misses the summary at row {summary_y}"
    );

    // Expand: the call renders below the summary as its own block, covered by
    // a tool hit rect so clicking anywhere on the call collapses the group.
    click_at(&mut h.app, 2, summary_y);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let header_y = (0..30)
        .find(|&y| {
            (0..39)
                .filter_map(|x| {
                    buf.cell(Position::new(x, y))
                        .map(|c| c.symbol().to_string())
                })
                .collect::<String>()
                .contains("✓ shell")
        })
        .expect("tool header rendered after expansion");
    let (rect, _) = h
        .app
        .tool_hits
        .iter()
        .copied()
        .find(|(r, _)| r.contains(2, header_y))
        .expect("a tool hit rect on the call's header");
    assert!(
        rect.contains(2, header_y),
        "the tool hit rect misses the tool header at row {header_y}"
    );
}

/// Copy/paste feedback goes to a toast, not the transcript: it is chrome about
/// the terminal, not part of the conversation, and it dismisses itself.
#[tokio::test]
async fn a_toast_paints_over_the_screen() {
    let mut h = Harness::new(vec![]).await;
    h.app.toasts.info("copied 2 lines");

    let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("copied 2 lines"),
        "the toast renders:\n{screen}"
    );
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| format!("{:?}", e.kind).contains("copied 2 lines")),
        "and stays out of the transcript"
    );
}

/// A poisoned clipboard — a multi-MB blob, which a web page can put there — is
/// capped at `MAX_PASTE_CHARS`: the editor buffer must not grow to a
/// multi-MB-per-frame re-wrap cost, and the login key field must not accept an
/// oversized paste that later lands in the auth file. The truncation is
/// warned, not silent.
#[tokio::test]
async fn an_oversized_paste_is_capped_and_warned() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let huge = "x".repeat(super::MAX_PASTE_CHARS + 10_000);
    h.app.on_paste(&huge);

    let buf = h.app.editor.content();
    assert_eq!(
        buf.chars().count(),
        super::MAX_PASTE_CHARS,
        "the buffer holds exactly the cap, not the full blob"
    );
    assert!(
        h.app
            .toasts
            .last_body()
            .is_some_and(|b| b.contains("paste too large")),
        "a truncation warning toast is showing"
    );
}

/// The login key field gets the same cap as the composer — an oversized paste
/// must not land in the auth file through a second, uncapped door.
#[tokio::test]
async fn an_oversized_login_paste_is_capped_too() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.login_modal = Some(super::LoginModal::Key {
        name: "openai".to_string(),
        label: "OpenAI".to_string(),
        warning: String::new(),
        input: String::new(),
    });
    let huge = "k".repeat(super::MAX_PASTE_CHARS + 10_000);
    h.app.on_paste(&huge);
    let LoginModal::Key { input, .. } = h.app.login_modal.as_ref().expect("modal open") else {
        panic!("login modal open");
    };
    assert!(
        input.chars().count() <= super::MAX_PASTE_CHARS,
        "the login field is capped too: {} chars",
        input.chars().count()
    );
}

/// A selection that runs to the right-hand edge copies the TEXT and stops: no
/// scrollbar column, and no run of padding behind it.
///
/// The regression: `draw_transcript` published the selectable rect from `area`
/// while drawing the text into `area.width - 1`, so a drag could reach one column
/// further right than anything was ever painted. Every copied line ended in the
/// scrollbar's `│`, and because a box-drawing character is not whitespace, the
/// trailing-blank trim stopped at it and kept the padding in front of it too.
#[tokio::test]
async fn a_selection_to_the_edge_copies_no_scrollbar_and_no_padding() {
    const WIDTH: u16 = 40;

    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::assistant("PICKME"));

    let mut term = Terminal::new(TestBackend::new(WIDTH, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let rect = h.app.transcript_rect;
    assert_eq!(
        rect.x + rect.w,
        WIDTH - 1,
        "the selectable rect stops one column short of the frame — that column is \
         the scrollbar's, and nothing writes text into it"
    );

    // Find the row the reply landed on, then select that whole row edge to edge.
    let row = (rect.y..rect.y + rect.h)
        .find(|&row| {
            (rect.x..rect.x + rect.w).any(|col| {
                term.backend()
                    .buffer()
                    .cell(ratatui::layout::Position::new(col, row))
                    .is_some_and(|c| c.symbol() == "P")
            })
        })
        .expect("the reply is on screen");

    let mut buf = term.backend().buffer().clone();
    let last = rect.x + rect.w - 1;
    let text = ui::paint_selection(&mut buf, rect, ((rect.x, row), (last, row)));

    assert!(
        text.contains("PICKME"),
        "the reply's text is copied: {text:?}"
    );
    assert!(
        !text.contains('│'),
        "no scrollbar column in the copied text: {text:?}"
    );
    assert_eq!(
        text,
        text.trim_end(),
        "and nothing trailing behind it: {text:?}"
    );
}

/// A selection that runs to the left-hand edge copies the TEXT and stops: no
/// `┃` border column, and no block padding in front of it.
///
/// The regression: `transcript_rect` began at the block's left edge, where a
/// user row draws its `┃` and its padding — so a drag across a user prompt (or
/// any multi-row selection, whose continuation rows start at the rect's left)
/// copied the border character into every line. The rect now begins at the
/// first content column, the way its right edge already stops before the
/// scrollbar column.
#[tokio::test]
async fn a_selection_to_the_edge_copies_no_border_bar_and_no_padding() {
    const WIDTH: u16 = 40;

    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    // A user prompt wears the `┃` border — the surface whose bar used to land
    // in the copied text.
    h.app.push_entry(Entry::user("PICKME"));

    let mut term = Terminal::new(TestBackend::new(WIDTH, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let rect = h.app.transcript_rect;
    let row = (rect.y..rect.y + rect.h)
        .find(|&row| {
            (rect.x..rect.x + rect.w).any(|col| {
                term.backend()
                    .buffer()
                    .cell(ratatui::layout::Position::new(col, row))
                    .is_some_and(|c| c.symbol() == "P")
            })
        })
        .expect("the reply is on screen");

    let mut buf = term.backend().buffer().clone();
    let last = rect.x + rect.w - 1;
    let text = ui::paint_selection(&mut buf, rect, ((rect.x, row), (last, row)));

    assert!(
        text.contains("PICKME"),
        "the reply's text is copied: {text:?}"
    );
    assert!(
        !text.contains('┃'),
        "no border bar in the copied text: {text:?}"
    );
    assert_eq!(
        text,
        text.trim(),
        "and nothing leading or trailing it: {text:?}"
    );
}

/// The scrollbar column is not text, so pressing on it starts no selection.
#[tokio::test]
async fn a_press_on_the_scrollbar_column_starts_no_selection() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    const WIDTH: u16 = 40;

    let mut h = Harness::new(vec![]).await;
    h.app.push_entry(Entry::assistant("something to look at"));
    let mut term = Terminal::new(TestBackend::new(WIDTH, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let rect = h.app.transcript_rect;
    let press = |column| MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row: rect.y + 1,
        modifiers: crossterm::event::KeyModifiers::empty(),
    };

    h.app.on_mouse(press(WIDTH - 1));
    assert!(
        h.app.selection.is_none(),
        "the scrollbar column holds no text, so a press there is not a drag"
    );

    // The last TEXT column still starts one, so the rect was not simply shrunk
    // out of usefulness.
    h.app.on_mouse(press(WIDTH - 2));
    assert!(
        h.app.selection.is_some(),
        "the rightmost text column is still selectable"
    );
}

/// The block chrome at the transcript's left edge is not text, so pressing on
/// it starts no selection — the same rule as the scrollbar column on the right.
/// Only the content band (two columns in, one short of the edge) is selectable.
#[tokio::test]
async fn a_press_on_the_left_padding_column_starts_no_selection() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    const WIDTH: u16 = 40;

    let mut h = Harness::new(vec![]).await;
    // A user row wears the `┃` at the very left — the chrome a press must skip.
    h.app.push_entry(Entry::user("something to look at"));
    let mut term = Terminal::new(TestBackend::new(WIDTH, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let rect = h.app.transcript_rect;
    let press = |column| MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row: rect.y + 1,
        modifiers: crossterm::event::KeyModifiers::empty(),
    };

    h.app.on_mouse(press(0));
    assert!(
        h.app.selection.is_none(),
        "the ┃ column holds no text, so a press there is not a drag"
    );
    h.app.on_mouse(press(1));
    assert!(
        h.app.selection.is_none(),
        "the padding column holds no text either"
    );
    h.app.on_mouse(press(rect.x));
    assert!(
        h.app.selection.is_some(),
        "the content band is where a drag starts"
    );
}

/// Copying from the input box grabs the content only — no `┃` (the prompt's
/// rule is at the pane's left edge), no padding — the same content band every
/// other surface selects.
#[tokio::test]
async fn input_box_copy_contains_no_border_or_padding() {
    const WIDTH: u16 = 40;

    let mut h = Harness::new(vec![]).await;
    h.app.editor.set_content("PICKME from the box");

    let mut term = Terminal::new(TestBackend::new(WIDTH, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let rect = h.app.input_rect;
    let row = (rect.y..rect.y + rect.h)
        .find(|&row| {
            (rect.x..rect.x + rect.w).any(|col| {
                term.backend()
                    .buffer()
                    .cell(ratatui::layout::Position::new(col, row))
                    .is_some_and(|c| c.symbol() == "P")
            })
        })
        .expect("the input text is on screen");

    let mut buf = term.backend().buffer().clone();
    let last = rect.x + rect.w - 1;
    let text = ui::paint_selection(&mut buf, rect, ((rect.x, row), (last, row)));

    assert!(
        text.contains("PICKME from the box"),
        "the input text is copied: {text:?}"
    );
    assert!(
        !text.contains('┃'),
        "the prompt's border rule stays out of the copy: {text:?}"
    );
    assert_eq!(
        text,
        text.trim(),
        "nothing leading or trailing the text: {text:?}"
    );
}

/// A todo-panel row copies its content only — the green rule at the panel's
/// left edge stays out of the copy, like the scrollbar does on the right.
#[tokio::test]
async fn todo_panel_copy_contains_no_rule() {
    const WIDTH: u16 = 50;

    let mut h = Harness::new(vec![]).await;
    *h.app.todos.lock().unwrap() = vec![hrdr_agent::Todo {
        content: "SHIP IT NOW".to_string(),
        id: 7,
        status: "in_progress".to_string(),
        evidence: None,
        waits_on: None,
    }];

    let mut term = Terminal::new(TestBackend::new(WIDTH, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let rect = h.app.transcript_rect;
    let row_text = |row: u16| -> String {
        (rect.x..rect.x + rect.w)
            .filter_map(|col| {
                term.backend()
                    .buffer()
                    .cell(ratatui::layout::Position::new(col, row))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let row = (rect.y..rect.y + rect.h)
        .find(|&row| row_text(row).contains("SHIP IT NOW"))
        .expect("the todo renders on screen");

    let mut buf = term.backend().buffer().clone();
    let last = rect.x + rect.w - 1;
    let text = ui::paint_selection(&mut buf, rect, ((rect.x, row), (last, row)));

    assert!(
        text.contains("SHIP IT NOW"),
        "the todo content is copied: {text:?}"
    );
    assert!(
        !text.contains('┃'),
        "the panel's green rule stays out of the copy: {text:?}"
    );
    assert_eq!(
        text,
        text.trim(),
        "nothing leading or trailing the row: {text:?}"
    );
}

/// Dragging across the transcript selects the cells under the pointer and, when
/// the button comes up, copies what they say — the drag never reaches the tool
/// block it started on, so selecting text can't toggle a block open.
#[tokio::test]
async fn dragging_the_transcript_selects_and_copies_instead_of_clicking() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("go"));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "c1".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: "SELECTABLE".into(),
        ok: true,
        done: true,
    }));

    let mut term = Terminal::new(TestBackend::new(40, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let (rect, _) = h.app.tool_hits.first().copied().expect("a tool hit rect");
    let mouse = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: crossterm::event::KeyModifiers::empty(),
    };

    // Press on the tool summary row, drag two cells along it, release. (The
    // summary block's first row is its top pad; the text sits one row down.)
    let summary_row = rect.y + 1;
    h.app.on_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        2,
        summary_row,
    ));
    h.app.on_mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        12,
        summary_row,
    ));
    assert!(h.app.selection.is_some(), "the drag started a selection");
    h.app.on_mouse(mouse(
        MouseEventKind::Up(MouseButton::Left),
        12,
        summary_row,
    ));
    assert!(h.app.pending_copy, "releasing a drag queues the copy");
    assert!(
        h.app.tool_groups.is_empty(),
        "a drag is not a click: it leaves the group state untouched"
    );

    // The frame after the release harvests the cells and reports the result.
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(!h.app.pending_copy, "the copy ran on the next frame");
    assert!(
        h.app.toasts.last_body().is_some(),
        "the copy says how it went in a toast"
    );

    // Anything that redraws those cells drops the selection.
    h.press(KeyCode::Char('x'));
    assert!(h.app.selection.is_none(), "a keypress clears the selection");
}

/// Select-to-copy works over the input pane too: a drag that starts and ends
/// inside the input box copies the text it crosses, exactly like a drag over
/// the transcript.
#[tokio::test]
async fn dragging_the_input_box_selects_and_copies() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut h = Harness::new(vec![]).await;
    h.type_str("hello");
    let mut term = Terminal::new(TestBackend::new(40, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let rect = h.app.input_rect;
    assert!(rect.h > 0, "the input pane was drawn");

    // The pane pads one row top and BLOCK_PAD_X columns left; find the `h` the
    // editor rendered — the typed word runs from there.
    let text_row = rect.y + 1;
    let start = (rect.x..rect.x + rect.w)
        .find(|&col| {
            term.backend()
                .buffer()
                .cell(ratatui::layout::Position::new(col, text_row))
                .is_some_and(|c| c.symbol() == "h")
        })
        .expect("the typed text renders in the input pane");
    let end = start + 4; // the five cells of "hello" are start..=end
    let mut buf = term.backend().buffer().clone();
    assert_eq!(
        ui::paint_selection(&mut buf, rect, ((start, text_row), (end, text_row))),
        "hello",
        "the cells under the drag hold the typed text"
    );

    let mouse = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: crossterm::event::KeyModifiers::empty(),
    };
    h.app.on_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        start,
        text_row,
    ));
    h.app.on_mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        end,
        text_row,
    ));
    assert!(
        h.app.selection.is_some(),
        "a press in the input box starts a selection"
    );
    h.app
        .on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), end, text_row));
    assert!(h.app.pending_copy, "releasing the drag queues the copy");

    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(!h.app.pending_copy, "the copy ran on the next frame");
    assert!(
        h.app.toasts.last_body().is_some(),
        "the copy says how it went in a toast"
    );
}

/// Select-to-copy works over the status bar too: dragging across its text
/// copies it, like the bottom line of any terminal.
#[tokio::test]
async fn dragging_the_status_bar_selects_and_copies() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut h = Harness::new(vec![]).await;
    h.app.statusbar_mode = hrdr_app::StatusBarMode::Truncate;
    let mut term = Terminal::new(TestBackend::new(40, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let rect = h.app.status_rect;
    assert!(rect.h > 0, "the status bar was drawn");

    // The block pads one row top; find the first text cell on its content row
    // (skipping the padding blanks and the left border) and select a short run.
    let text_row = rect.y + 1;
    let start = (rect.x..rect.x + rect.w)
        .find(|&col| {
            term.backend()
                .buffer()
                .cell(ratatui::layout::Position::new(col, text_row))
                .is_some_and(|c| !c.symbol().trim().is_empty() && c.symbol() != "│")
        })
        .expect("the status bar has text to select");
    let end = start + 2;
    let mut buf = term.backend().buffer().clone();
    let expected = ui::paint_selection(&mut buf, rect, ((start, text_row), (end, text_row)));
    assert!(
        !expected.trim().is_empty(),
        "the cells under the status drag hold real text"
    );

    let mouse = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: crossterm::event::KeyModifiers::empty(),
    };
    h.app.on_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        start,
        text_row,
    ));
    h.app.on_mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        end,
        text_row,
    ));
    assert!(
        h.app.selection.is_some(),
        "a press in the status bar starts a selection"
    );
    h.app
        .on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), end, text_row));
    assert!(h.app.pending_copy, "releasing the drag queues the copy");

    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(!h.app.pending_copy, "the copy ran on the next frame");
    assert!(
        h.app.toasts.last_body().is_some(),
        "the copy says how it went in a toast"
    );
}

/// The per-turn stats line closes the turn's block instead of opening one of its
/// own: same background as the reply, above the `#N assistant` label.
#[tokio::test]
async fn the_stats_line_rides_on_the_turns_block() {
    let mut h = Harness::new(vec![MockReply::Text("all done".into())]).await;
    h.submit("run it").await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    // The first-save toast ("session saved as …") would cover the top rows this
    // test asserts on; it is transient chrome, so drop it before drawing.
    h.app.toasts = hjkl_holler::HollerBus::new();

    let mut term = Terminal::new(TestBackend::new(46, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);

    let row_of = |needle: &str| -> u16 {
        (0..30)
            .find(|&y| {
                (0..45)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap_or_else(|| panic!("no row containing {needle:?}:\n{screen}"))
    };
    let bg_at = |y: u16| buf.cell(Position::new(2, y)).unwrap().bg;

    let reply_y = row_of("all done");
    let stats_y = row_of("tok/s");

    // Inside the reply's block: same background, no separator between them.
    assert_eq!(
        bg_at(stats_y),
        bg_at(reply_y),
        "stats share the block:\n{screen}"
    );
    assert_ne!(bg_at(stats_y), h.app.theme.stats_bg, "no block of its own");
    // Ordering: the reply, then the stats that close its block.
    assert!(reply_y < stats_y, "stats follow the reply");
    // A user prompt block sits above, on its own background.
    assert_ne!(bg_at(reply_y), bg_at(row_of("run it")));
}

/// A user prompt renders through the same path as the model's output: markdown
/// is parsed, and the text uses the same foreground color. Only the block's
/// background differs.
///
/// Regression: prompts were emitted as raw styled lines in a bespoke `user`
/// color, so `**bold**` showed its asterisks and the two spoke in different
/// colors.
#[tokio::test]
async fn user_prompts_render_like_the_models_output() {
    let mut h = Harness::new(vec![MockReply::Text("**reply** text".into())]).await;
    h.submit("**prompt** text").await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    // The status bar carries the auto-derived session name — the directory's
    // basename under the default `cwd` policy (a `msg` policy would echo the
    // first message, `**` included). This test is about the transcript, so clear
    // it to keep the `*`-free assertion focused there.
    h.app.state_mut().name.clear();
    // The first-save toast would cover the top rows; drop it before drawing.
    h.app.toasts = hjkl_holler::HollerBus::new();

    let mut term = Terminal::new(TestBackend::new(44, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);

    // Markdown is parsed on both sides: no literal `**` survives.
    assert!(!screen.contains('*'), "markdown not rendered:\n{screen}");
    assert!(screen.contains("prompt text"), "{screen}");
    assert!(screen.contains("reply text"), "{screen}");

    let cell_of = |needle: &str| {
        let y = (0..30)
            .find(|&y| {
                (0..43)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap_or_else(|| panic!("no row containing {needle:?}:\n{screen}"));
        // Column 2 is the first content column; `**bold**` starts there.
        let c = buf.cell(Position::new(2, y)).unwrap();
        (c.fg, c.bg, c.modifier)
    };
    let (prompt_fg, prompt_bg, prompt_mod) = cell_of("prompt text");
    let (reply_fg, reply_bg, reply_mod) = cell_of("reply text");

    // Same foreground, and the bold span survived on both.
    assert_eq!(prompt_fg, reply_fg, "prompt and reply share a foreground");
    assert!(prompt_mod.contains(ratatui::style::Modifier::BOLD));
    assert!(reply_mod.contains(ratatui::style::Modifier::BOLD));

    // Only the background differs.
    assert_eq!(prompt_bg, h.app.theme.user_bg);
    assert_eq!(reply_bg, Color::Reset);
}

/// Fenced code renders at the block's own indentation, with no language tag row
/// above it — it is the file's text, not a framed widget.
///
/// Regression: code blocks were padded into a solid rectangle (an extra leading
/// column) and prefixed with a dim `rs` tag line.
#[tokio::test]
async fn fenced_code_has_no_extra_indent_or_language_row() {
    let mut h = Harness::new(vec![MockReply::Text(
        "text\n\n```rs\nfn main() {\n    let x = 1;\n}\n```\n".into(),
    )])
    .await;
    h.submit("go").await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    // The first-save toast would cover the top rows; drop it before drawing.
    h.app.toasts = hjkl_holler::HollerBus::new();

    let mut term = Terminal::new(TestBackend::new(44, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);
    let rows: Vec<&str> = screen.lines().collect();

    let prose_y = rows
        .iter()
        .position(|l| l.contains("text"))
        .expect("prose rendered");
    let indent = |l: &str| l.len() - l.trim_start().len();

    // No `rs` tag row between the prose and the code.
    assert!(
        rows[prose_y + 1].contains("fn main()"),
        "a language row was inserted:\n{screen}"
    );
    // The code starts in the same column as the prose around it…
    assert_eq!(
        indent(rows[prose_y + 1]),
        indent(rows[prose_y]),
        "code is indented past the prose:\n{screen}"
    );
    // …and the file's own indentation is preserved exactly.
    assert_eq!(
        indent(rows[prose_y + 2]) - indent(rows[prose_y]),
        4,
        "the file's 4-space indent changed:\n{screen}"
    );
}

/// A blank separator row appears only between two *tinted* blocks. Their padded
/// rows carry their backgrounds, so a prompt and the tool call it triggered — or
/// two tool calls — would otherwise merge into one slab. A block on the terminal
/// background already begins and ends in a blank row, so it needs no separator
/// on either side.
///
/// Two untinted blocks are the other way round: each contributes a plain blank
/// pad row, and two is one too many between the model's thought and its output —
/// so one is dropped.
///
/// The "tool" blocks are `edit`/`replace` calls: they always render (they never
/// group), so each is its own tinted block — the fixture is about the separator
/// rows between blocks, not about tool grouping.
///
/// prompt │ tool │ tool │ thought │ tool │ output
///        ↑blank ↑blank ↑         ↑      ↑
#[tokio::test]
async fn separator_rows_appear_only_between_tinted_blocks() {
    let tool = |id: &str, name: &str, args: &str| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: name.into(),
            args: args.into(),
            result: format!("res-{id}"),
            ok: true,
            done: true, // the results are the row anchors below
        })
    };
    let mut h = Harness::new(vec![]).await;
    h.app.verbose = true;
    h.app.thinking = true; // the "thought" row is an anchor below
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("prompt"));
    h.app.push_entry(tool("a", "edit", r#"{"path":"edit-me"}"#));
    h.app
        .push_entry(tool("b", "replace", r#"{"path":"replace-me"}"#));
    h.app.push_entry(Entry::reasoning("thought"));
    h.app.push_entry(tool("c", "edit", r#"{"path":"edit-c"}"#));
    h.app.push_entry(Entry::assistant("output"));
    h.app
        .push_entry(tool("d", "replace", r#"{"path":"replace-d"}"#));

    let mut term = Terminal::new(TestBackend::new(40, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);

    let row_of = |needle: &str| -> u16 {
        (0..40)
            .find(|&y| {
                (0..39)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap_or_else(|| panic!("no row containing {needle:?}:\n{screen}"))
    };
    // Blank rows strictly between two blocks' content rows. Two blocks always
    // contribute their own bottom + top pad; a separator makes it three.
    let blank = |y: u16| {
        without_bar(
            &(0..39)
                .filter_map(|x| {
                    buf.cell(Position::new(x, y))
                        .map(|c| c.symbol().to_string())
                })
                .collect::<String>(),
        )
        .is_empty()
    };
    let gap = |from: u16, to: u16| (from + 1..to).filter(|&y| blank(y)).count();

    // Anchor on each block's *last* content row and the next block's first.
    let (prompt_end, a_end, b_end) = (row_of("prompt"), row_of("res-a"), row_of("res-b"));
    let (thought, c_end) = (row_of("thought"), row_of("res-c"));

    // Tinted → tinted: both blocks' pads, plus a separator row between them.
    assert_eq!(
        gap(prompt_end, row_of("edit-me")),
        3,
        "prompt → tool needs a separator:\n{screen}"
    );
    assert_eq!(
        gap(a_end, row_of("replace-me")),
        3,
        "tool → tool needs a separator:\n{screen}"
    );

    // Tinted → untinted and back: just the two pads, no separator.
    assert_eq!(gap(b_end, thought), 2, "tool → thought:\n{screen}");
    assert_eq!(
        gap(thought, row_of("edit-c")),
        2,
        "thought → tool:\n{screen}"
    );
    assert_eq!(gap(c_end, row_of("output")), 2, "tool → output:\n{screen}");
}

/// The model's thought and the output that follows it are separated by a single
/// blank row, not two.
///
/// Regression: each block contributes a blank padded row (below and above), and
/// with neither tinted they stacked into a two-row gap.
#[tokio::test]
async fn a_thought_and_the_output_after_it_share_one_blank_row() {
    let mut h = Harness::new(vec![]).await;
    h.app.verbose = true;
    h.app.thinking = true; // the "thinking here" row is an anchor below
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Reasoning {
        text: "thinking here".into(),
        took_ms: Some(1_100),
    }));
    h.app.push_entry(Entry::assistant("the output"));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "ls".into(),
        args: "{}".into(),
        result: "res".into(),
        ok: true,
        done: true,
    }));

    let mut term = Terminal::new(TestBackend::new(40, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);

    let row_of = |needle: &str| -> u16 {
        (0..30)
            .find(|&y| {
                (0..39)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap_or_else(|| panic!("no row containing {needle:?}:\n{screen}"))
    };
    let blank = |y: u16| {
        without_bar(
            &(0..39)
                .filter_map(|x| {
                    buf.cell(Position::new(x, y))
                        .map(|c| c.symbol().to_string())
                })
                .collect::<String>(),
        )
        .is_empty()
    };
    let gap = |from: u16, to: u16| (from + 1..to).filter(|&y| blank(y)).count();

    // Untinted → untinted: exactly one blank row.
    assert_eq!(
        gap(row_of("thinking here"), row_of("the output")),
        1,
        "thought → output:\n{screen}"
    );
    // Untinted → tinted: the summary's first row IS the tool summary now (no
    // pad above it), so only the assistant block's own bottom pad separates it.
    assert_eq!(
        gap(row_of("the output"), row_of("listed 1 directory")),
        1,
        "output → tool:\n{screen}"
    );
}

/// Collapsing an expanded tool group pulls its summary to the top of the
/// viewport rather than letting it slide.
///
/// Regression: `scroll_offset` is measured from the *bottom*, so shrinking the
/// transcript kept the view the same distance from the end — the block the user
/// was reading jumped up by however many rows it lost.
#[tokio::test]
async fn collapsing_a_tool_group_keeps_its_summary_at_the_top_of_the_view() {
    let long: String = (0..40).map(|i| format!("line {i}\n")).collect();
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("go"));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "c1".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: long,
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "c2".into(),
        name: "read".into(),
        args: r#"{"path":"x"}"#.into(),
        result: String::new(),
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::assistant("after"));
    // Enough filler that the transcript still overflows the viewport AFTER the
    // collapse — the pin-keeps-top behavior only exists for a scrolled-up view.
    for i in 0..20 {
        h.app.push_entry(Entry::assistant(format!("filler {i}")));
    }
    // The group is expanded: the calls fan out and the transcript is tall.
    let entry = h.app.active_tool_entry("c1");
    h.app.active_tool_groups_mut().insert(entry);

    let mut term = Terminal::new(TestBackend::new(40, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    // Scroll up until the group summary is on screen, mid-viewport.
    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let header_row = |term: &Terminal<TestBackend>| -> Option<u16> {
        let buf = term.backend().buffer();
        (0..20).find(|&y| {
            (0..39)
                .filter_map(|x| {
                    buf.cell(Position::new(x, y))
                        .map(|c| c.symbol().to_string())
                })
                .collect::<String>()
                .contains("ran 1 command · read 1 file")
        })
    };
    let before = header_row(&term).expect("group summary on screen");
    assert!(h.app.scroll_offset > 0, "the reader is scrolled up");

    // Click the summary: the group folds, and its top comes to the viewport's top.
    let (rect, _) = h.app.tool_hits.first().copied().expect("a tool hit rect");
    assert!(rect.contains(2, before));
    click_at(&mut h.app, 2, before);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let after = header_row(&term).expect("the summary is still on screen");
    let screen = buffer_to_string(term.backend().buffer());
    assert_eq!(
        after, before,
        "collapsing must keep the summary on the same screen row, not jump it:\n{screen}"
    );
}

/// Expanding a collapsed group must not scroll the view: the top of the
/// viewport stays focused on the same line, and the summary the click landed
/// on stays on the same screen row while the calls fan out beneath it.
///
/// Regression: the toggle pinned the entry's top to the TOP of the viewport,
/// so clicking a summary mid-viewport yanked the whole view up to it.
#[tokio::test]
async fn expanding_a_tool_group_keeps_the_viewport_on_the_same_line() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("go"));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "c1".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: "LONG-RESULT".into(),
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "c2".into(),
        name: "read".into(),
        args: r#"{"path":"x"}"#.into(),
        result: String::new(),
        ok: true,
        done: true,
    }));
    // Enough filler that the transcript overflows the viewport.
    for i in 0..20 {
        h.app.push_entry(Entry::assistant(format!("filler {i}")));
    }

    let mut term = Terminal::new(TestBackend::new(40, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    // Scroll up: the summary sits mid-viewport, not at the top.
    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let row_of = |term: &Terminal<TestBackend>, needle: &str| -> u16 {
        let buf = term.backend().buffer();
        (0..20)
            .find(|&y| {
                (0..39)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap_or_else(|| panic!("no row containing {needle:?}"))
    };
    let before = row_of(&term, "ran 1 command · read 1 file");
    assert!(
        before > 2,
        "the summary should be mid-viewport for this test, got row {before}"
    );
    assert!(h.app.scroll_offset > 0, "the reader is scrolled up");

    // Click the summary: the group expands, and the summary stays put.
    let (rect, _) = h.app.tool_hits.first().copied().expect("a tool hit rect");
    assert!(rect.contains(2, before));
    click_at(&mut h.app, 2, before);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let after = row_of(&term, "ran 1 command · read 1 file");
    let screen = buffer_to_string(term.backend().buffer());
    assert_eq!(
        after, before,
        "expanding must keep the summary on the same screen row:\n{screen}"
    );
    assert!(
        screen.contains("LONG-RESULT"),
        "the call fanned out below the summary:\n{screen}"
    );
}

/// A running call renders only its group's summary — the live preview is
/// `/verbose` territory — and its output folds behind the summary once it
/// completes. When several calls run at once, none of their bodies show;
/// expanding the group reveals every call.
#[tokio::test]
async fn a_running_call_renders_only_its_summary_until_expanded() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let tool = |id: &str, name: &str, done: bool| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: name.into(),
            args: "{}".into(),
            result: if done {
                format!("result-{id}")
            } else {
                format!("partial-{id}")
            },
            ok: true,
            done,
        })
    };

    // The first call lands and runs: it is its own summary, and its streaming
    // output stays hidden until the group is expanded or `/verbose` is on.
    h.app.push_entry(tool("a", "shell", false));
    let screen = h.render();
    assert!(
        screen.contains("running 1 command"),
        "a running lone call gets a summary:\n{screen}"
    );
    assert!(
        !screen.contains("partial-a"),
        "a running call shows no live preview:\n{screen}"
    );

    // A second call arrives while the first still runs: both join the summary,
    // and neither call's body shows.
    h.app.push_entry(tool("b", "read", false));
    let screen = h.render();
    assert!(
        screen.contains("running 1 command · reading 1 file"),
        "the new call updates the summary, it does not open a new entry:\n{screen}"
    );
    assert!(
        !screen.contains("partial-a") && !screen.contains("partial-b"),
        "no running call previews outside `/verbose`:\n{screen}"
    );

    // The calls finish; everything folds behind the settled summary.
    h.app.transcript_mut().iter_mut().for_each(|e| {
        if let EntryKind::Tool { done, result, .. } = &mut e.kind {
            *done = true;
            result.push_str("done");
        }
    });
    let screen = h.render();
    assert!(
        screen.contains("ran 1 command · read 1 file"),
        "the settled summary keeps the merged sections:\n{screen}"
    );
    assert!(
        !screen.contains("done"),
        "finished calls fold behind the summary:\n{screen}"
    );

    // Expanding reveals every call — the newest included — as a child item.
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);
    let screen = h.render();
    assert!(
        screen.contains("✓ shell") && screen.contains("✓ read"),
        "expanding shows the calls inside the summary:\n{screen}"
    );
}

/// A summary update rewrites only the rows it owns: when a new call joins an
/// open group — or the group settles — the summary row is the only one that
/// changes; every other row of the buffer is untouched, so the render cannot
/// jump or flicker while the summary counts up. (The group chunk is rebuilt
/// fresh each frame; the guarantee is that the rebuild is layout-stable.)
#[tokio::test]
async fn a_tool_summary_update_rewrites_only_its_own_row() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let tool = |id: &str, name: &str, done: bool| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: name.into(),
            args: "{}".into(),
            result: String::new(),
            ok: true,
            done,
        })
    };
    for i in 0..6 {
        h.app
            .push_entry(Entry::assistant(format!("filler {i}\nline\nline\nline")));
    }

    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    h.app.push_entry(tool("a", "shell", false));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let before = term.backend().buffer().clone();

    // A second call joins the group: the summary counts it in place — nothing
    // else moves, because a collapsed group renders no call bodies.
    h.app.push_entry(tool("b", "read", false));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let joined = term.backend().buffer().clone();
    let summary_row = screen_row_of(&term, "running 1 command · reading 1 file")
        .expect("the summary is on screen");
    assert_eq!(
        changed_rows(&before, &joined),
        vec![summary_row],
        "a merged running call must touch only the summary row"
    );

    // A completed call joining folds instead: the summary counts it, and
    // nothing else moves at all — the height is unchanged.
    h.app.push_entry(tool("c", "shell", true));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let joined2 = term.backend().buffer().clone();
    let summary_row = screen_row_of(&term, "running 2 commands · reading 1 file")
        .expect("the summary is on screen");
    assert_eq!(
        changed_rows(&joined, &joined2),
        vec![summary_row],
        "a folded merge must touch only the summary row"
    );

    // Settling: the summary goes past tense — it was already the group's only
    // row, so the view does not move. The row-exact guarantee only covers
    // height-preserving updates; assert the summary settled and no spinner
    // remains.
    h.app.transcript_mut().iter_mut().for_each(|e| {
        if let EntryKind::Tool { done, .. } = &mut e.kind {
            *done = true;
        }
    });
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let settled = buffer_to_string(term.backend().buffer());
    assert!(
        settled.contains("ran 2 commands · read 1 file"),
        "the settled summary keeps the merged sections:\n{settled}"
    );
    assert!(
        !settled.contains("⠹"),
        "settling stops the summary's spinner:\n{settled}"
    );
}

/// An expanded group's settled calls render in full — one expansion level, no
/// per-call preview truncation.
#[tokio::test]
async fn an_expanded_group_renders_settled_calls_in_full() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let long: String = (0..20)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: long,
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "b".into(),
        name: "read".into(),
        args: r#"{"path":"x"}"#.into(),
        result: "SHORT".into(),
        ok: true,
        done: true,
    }));
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);

    let mut term = Terminal::new(TestBackend::new(60, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("line 0"),
        "the head of a long settled result renders in full:\n{screen}"
    );
    assert!(
        screen.contains("line 19"),
        "the tail of a long settled result renders in full:\n{screen}"
    );
    assert!(
        !screen.contains("earlier line(s)"),
        "no preview truncation marker on settled calls:\n{screen}"
    );
    assert!(screen.contains("SHORT"), "a short result renders in full");
}

/// Clicking a rendered call inside an expanded group collapses the whole group
/// back to its summary line.
#[tokio::test]
async fn clicking_a_call_inside_an_expanded_group_collapses_the_group() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let long: String = (0..20)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: long,
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "b".into(),
        name: "read".into(),
        args: r#"{"path":"x"}"#.into(),
        result: "SHORT".into(),
        ok: true,
        done: true,
    }));
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);

    let mut term = Terminal::new(TestBackend::new(60, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let call_row = screen_row_of(&term, "line 19").expect("the rendered call on screen");
    click_at(&mut h.app, 5, call_row);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        h.app.tool_groups.is_empty(),
        "clicking a rendered call collapses the group"
    );
    assert!(
        screen.contains("ran 1 command · read 1 file"),
        "the summary remains visible:\n{screen}"
    );
    assert!(
        !screen.contains("line 19") && !screen.contains("SHORT"),
        "all calls fold back behind the summary:\n{screen}"
    );
}

/// A still-running call inside an expanded group keeps its live tail while it
/// streams; settling switches it to its full output.
#[tokio::test]
async fn a_running_call_in_an_expanded_group_shows_its_live_tail() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let long: String = (0..20)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: long,
        ok: true,
        done: false,
    }));
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);

    let mut term = Terminal::new(TestBackend::new(60, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("live · 12 earlier line(s)"),
        "a running call shows its live tail marker:\n{screen}"
    );
    assert!(
        !screen.contains("line 0"),
        "older output is trimmed while running:\n{screen}"
    );
    assert!(
        screen.contains("line 19"),
        "the newest output is visible:\n{screen}"
    );
}

/// `/verbose` renders grouped calls in full regardless of whether the group is
/// in `tool_groups`.
#[tokio::test]
async fn verbose_renders_long_grouped_calls_in_full_regardless_of_group_state() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let long: String = (0..20)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: long,
        ok: true,
        done: true,
    }));
    assert!(h.app.tool_groups.is_empty());
    h.app.verbose = true;

    let mut term = Terminal::new(TestBackend::new(60, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("line 0") && screen.contains("line 19"),
        "/verbose renders the full call regardless of group state:\n{screen}"
    );
}

/// Clicking a padding gap between an expanded group's call boxes — not a call,
/// not the summary — folds the whole group back to its summary line.
#[tokio::test]
async fn clicking_a_gap_between_calls_collapses_the_group() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: "{}".into(),
        result: "RESULT-A".into(),
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "b".into(),
        name: "read".into(),
        args: "{}".into(),
        result: "RESULT-B".into(),
        ok: true,
        done: true,
    }));
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);

    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        buffer_to_string(term.backend().buffer()).contains("RESULT-A"),
        "the group is expanded"
    );
    // The summary is the first row of the chunk; the row below it is the
    // first box's top padding — a gap between the summary and the call.
    let summary_row =
        screen_row_of(&term, "ran 1 command · read 1 file").expect("the summary on screen");
    click_at(&mut h.app, 5, summary_row + 1);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(h.app.tool_groups.is_empty(), "a gap click folds the group");
    assert!(
        !screen.contains("RESULT-A"),
        "the calls fold behind the summary:\n{screen}"
    );
}

/// A hidden thought's summary updates in place too: settling from
/// `⠹ Thinking for 1s` to `✓ Thought for 1m 32s` rewrites the summary
/// row and nothing else, so the render cannot jump while the thought finishes.
#[tokio::test]
async fn a_thinking_summary_update_rewrites_only_its_own_row() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    for i in 0..6 {
        h.app
            .push_entry(Entry::assistant(format!("filler {i}\nline\nline\nline")));
    }
    h.app.push_entry(Entry::now(EntryKind::Reasoning {
        text: "a private thought\nsecond line".into(),
        took_ms: None,
    }));

    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let before = term.backend().buffer().clone();
    assert!(
        screen_row_of(&term, "Thinking for").is_some(),
        "the running summary is on screen"
    );

    // Settle the thought: the summary flips to the check form, in place.
    h.app.transcript_mut().iter_mut().for_each(|e| {
        if let EntryKind::Reasoning { took_ms, .. } = &mut e.kind {
            *took_ms = Some(92_000);
        }
    });
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let after = term.backend().buffer().clone();
    let summary_row =
        screen_row_of(&term, "Thought for 1m 32s").expect("the settled summary is on screen");
    assert_eq!(
        changed_rows(&before, &after),
        vec![summary_row],
        "settling a thought must touch only its summary row"
    );
}

/// The rows whose cell contents differ between two rendered buffers.
fn changed_rows(a: &Buffer, b: &Buffer) -> Vec<u16> {
    (0..a.area.height.min(b.area.height))
        .filter(|&y| {
            (0..a.area.width.min(b.area.width)).any(|x| {
                a.cell(Position::new(x, y)).map(|c| c.symbol())
                    != b.cell(Position::new(x, y)).map(|c| c.symbol())
            })
        })
        .collect()
}

/// A hidden thought folds behind a summary entry — `✓ Thought for 1m 32s` —
/// that expands to the full thought on click and folds back behind the
/// summary on a second click, exactly like a tool group's summary.
#[tokio::test]
async fn a_hidden_thought_folds_behind_a_summary_and_expands_on_click() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Reasoning {
        text: "SECRET-THOUGHT".into(),
        took_ms: Some(92_000),
    }));
    h.app.push_entry(Entry::assistant("the answer"));

    // Level 0: one summary line — the thought itself stays hidden.
    let screen = h.render();
    let summary_row = line_index_of(&screen, "Thought for 1m 32s")
        .unwrap_or_else(|| panic!("the summary line:\n{screen}"));
    assert!(
        !screen.contains("SECRET-THOUGHT"),
        "the thought stays folded:\n{screen}"
    );

    // Click the summary: the full thought replaces it (the same block
    // `/thinking on` would render), and a click anywhere on it folds it back.
    click_at(&mut h.app, 2, summary_row);
    let screen = h.render();
    assert!(
        screen.contains("SECRET-THOUGHT"),
        "clicking the summary opens the thought:\n{screen}"
    );
    assert!(
        !screen.contains("Thought for 1m 32s"),
        "the block replaces the summary while open, like /thinking on:\n{screen}"
    );

    // Click it again: folded back behind the summary.
    let thought_row = line_index_of(&screen, "SECRET-THOUGHT")
        .unwrap_or_else(|| panic!("the open thought:\n{screen}"));
    click_at(&mut h.app, 2, thought_row);
    let screen = h.render();
    assert!(
        !screen.contains("SECRET-THOUGHT"),
        "a second click folds the thought back:\n{screen}"
    );
}

/// Clicking a *streaming* thought's summary opens it and keeps it open as more
/// tokens arrive. Its content hash changes with every chunk, so the open state
/// keys on the entry's index — keyed on the hash, the next token would silently
/// fold the open thought back to its summary.
#[tokio::test]
async fn an_open_streaming_thought_stays_open_as_it_streams() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Reasoning {
        text: "the first words".into(),
        took_ms: None,
    }));
    h.app.push_entry(Entry::assistant("the answer"));

    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let summary_row =
        screen_row_of(&term, "Thinking for").expect("the streaming summary on screen");
    click_at(&mut h.app, 2, summary_row);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        buffer_to_string(term.backend().buffer()).contains("the first words"),
        "clicking opens the streaming thought"
    );

    // More tokens arrive: the text grows and the content hash changes.
    h.app.transcript_mut().iter_mut().for_each(|e| {
        if let EntryKind::Reasoning { text, .. } = &mut e.kind {
            text.push_str(", and more words keep coming");
            e.refresh_hash();
        }
    });
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("and more words keep coming"),
        "the streamed text renders:\n{screen}"
    );
    assert!(
        !screen.contains("Thinking for"),
        "the thought stays open — no summary, no auto-close:\n{screen}"
    );
}

/// While a thought is still streaming it reads `⠹ Thinking for 1s` with the
/// loader mark; once it settles the mark becomes ✓ and the summary reads
/// `✓ Thought for 1m 32s` — the same verb change and marks a tool
/// group's summary uses.
#[tokio::test]
async fn a_running_thought_reads_thinking_with_the_loader_mark() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Reasoning {
        text: "a thought".into(),
        took_ms: None,
    }));
    let screen = h.render();
    assert!(
        screen.contains("Thinking for"),
        "running reads Thinking, not Thought:\n{screen}"
    );
    assert!(
        !screen.contains("Thought for"),
        "the settled form appears only after the block ends:\n{screen}"
    );
    assert!(
        !screen.contains("✓ Thinking"),
        "the running mark is the loader, not the check:\n{screen}"
    );

    // Settle it: the check appears and the verb flips.
    h.app.transcript_mut().iter_mut().for_each(|e| {
        if let EntryKind::Reasoning { took_ms, .. } = &mut e.kind {
            *took_ms = Some(92_000);
        }
    });
    let screen = h.render();
    assert!(
        screen.contains("✓ Thought for 1m 32s"),
        "settled reads ✓ Thought for …:\n{screen}"
    );
}

/// The tool summary is the group's first row — no pad above it — with exactly
/// one blank row under it, so an expanded group's first call never sits flush
/// against the summary line.
#[tokio::test]
async fn a_tool_summary_has_no_pad_above_and_one_blank_below() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::assistant("context"));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: "{}".into(),
        result: "RESULT-A".into(),
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "b".into(),
        name: "read".into(),
        args: "{}".into(),
        result: "RESULT-B".into(),
        ok: true,
        done: true,
    }));

    // Collapsed: the summary is the group's first row, one blank under it.
    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let row_of = |needle: &str| -> u16 {
        (0..30)
            .find(|&y| {
                (0..59)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap_or_else(|| panic!("no row containing {needle:?}"))
    };
    let blank = |y: u16| {
        (0..59)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect::<String>()
            .trim()
            .is_empty()
    };
    let summary = row_of("ran 1 command · read 1 file");
    // The row above the summary is the previous block's own bottom pad — and
    // text above that — so the group adds no pad of its own above the line.
    assert!(
        blank(summary - 1),
        "one pad row above the summary:\n{}",
        buffer_to_string(buf)
    );
    assert!(
        !blank(summary - 2),
        "the row above that is the previous block's text — no group pad:\n{}",
        buffer_to_string(buf)
    );
    assert!(!blank(summary), "the summary row itself holds text");
    assert!(
        blank(summary + 1),
        "one blank row under the summary:\n{}",
        buffer_to_string(buf)
    );

    // Expanded: summary, one blank, then the first call's box.
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let row_of = |needle: &str| -> u16 {
        (0..30)
            .find(|&y| {
                (0..59)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap_or_else(|| panic!("no row containing {needle:?}"))
    };
    let blank = |y: u16| {
        (0..59)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect::<String>()
            .trim()
            .is_empty()
    };
    let summary = row_of("ran 1 command · read 1 file");
    let result_a = row_of("RESULT-A");
    assert!(
        blank(summary + 1),
        "one blank row under the summary:\n{}",
        buffer_to_string(buf)
    );
    assert!(
        result_a > summary + 1,
        "the first call starts below the blank, not flush against the summary:\n{}",
        buffer_to_string(buf)
    );
    // The blank before the box is on the page — the box's tint starts below
    // it, on the box's own top pad.
    let bg_at = |y: u16| buf.cell(Position::new(2, y)).unwrap().bg;
    assert_eq!(
        bg_at(summary + 1),
        Color::Reset,
        "the blank before the box is on the page:\n{}",
        buffer_to_string(buf)
    );
    assert_eq!(
        bg_at(summary + 2),
        h.app.theme.user_bg,
        "the box tint starts below the page blank:\n{}",
        buffer_to_string(buf)
    );
}

/// The screen row of the first line containing `needle`, in a `render()`-style
/// newline-joined buffer string.
fn line_index_of(screen: &str, needle: &str) -> Option<u16> {
    screen
        .lines()
        .position(|l| l.contains(needle))
        .map(|i| i as u16)
}

/// The screen row of the first row containing `needle` in the terminal's
/// current buffer, or `None` when it is off-screen.
fn screen_row_of(term: &Terminal<TestBackend>, needle: &str) -> Option<u16> {
    let buf = term.backend().buffer();
    (0..buf.area.height).find(|&y| {
        (0..buf.area.width.saturating_sub(1))
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect::<String>()
            .contains(needle)
    })
}

/// The screen row the transcript area's LAST row — where the scrollbar's `↓`
/// end symbol renders (the rightmost column). The transcript area is the
/// full-width top chunk, so the `↓` sits in the terminal's last column.
fn scrollbar_end_row(screen: &str) -> Option<u16> {
    let rows: Vec<&str> = screen.lines().collect();
    rows.iter()
        .enumerate()
        .rev()
        .find(|(_, l)| l.ends_with('↓'))
        .map(|(i, _)| i as u16)
}

/// Scrolled up, new content streaming in must not move the viewport: the view
/// stays on the same content rows. The `scroll_offset` compensation in
/// `draw_chunks` adds however many rows `max_scroll` grew so the from-top
/// position is preserved.
///
/// A new tool call that merges into a collapsed group below the marker changes
/// nothing — the folded summary's height is the same whether it holds one call
/// or three — so the marker must not budge.
#[tokio::test]
async fn a_merged_tool_call_keeps_the_scrolled_up_viewport() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let tool = |id: &str, name: &str| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: name.into(),
            args: "{}".into(),
            result: String::new(),
            ok: true,
            done: true,
        })
    };
    h.app.push_entry(Entry::assistant("PIN-MARKER"));
    h.app.push_entry(tool("a", "shell"));
    h.app.push_entry(tool("b", "read"));
    for i in 0..12 {
        h.app.push_entry(Entry::assistant(format!("filler {i}")));
    }

    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        h.app.max_scroll > 0,
        "the transcript overflows the viewport"
    );

    // Scroll to the top: the marker is on screen, the group right below it.
    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let before = screen_row_of(&term, "PIN-MARKER").expect("marker on screen");
    assert!(h.app.scroll_offset > 0, "scrolled up");

    // A new tool call merges into the collapsed group below the marker.
    h.app.push_entry(tool("c", "shell"));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let after = screen_row_of(&term, "PIN-MARKER").expect("marker still on screen");
    assert_eq!(
        after,
        before,
        "the viewport moved:\n{}",
        buffer_to_string(term.backend().buffer())
    );
}

/// The same pin holds when the group is expanded and the merged call GROWS it:
/// the growth sits between the marker and the filler, and the compensation
/// must keep the marker on the same screen row.
#[tokio::test]
async fn an_expanded_group_growing_keeps_the_scrolled_up_viewport() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let tool = |id: &str, name: &str| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: name.into(),
            args: "{}".into(),
            result: format!("result-{id}"),
            ok: true,
            done: true,
        })
    };
    h.app.push_entry(Entry::assistant("PIN-MARKER"));
    h.app.push_entry(tool("a", "shell"));
    h.app.push_entry(tool("b", "read"));
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);
    for i in 0..12 {
        h.app.push_entry(Entry::assistant(format!("filler {i}")));
    }

    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        h.app.max_scroll > 0,
        "the transcript overflows the viewport"
    );

    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let before = screen_row_of(&term, "PIN-MARKER").expect("marker on screen");
    assert!(h.app.scroll_offset > 0, "scrolled up");

    // A new tool call merges into the expanded group: it grows in place.
    h.app.push_entry(tool("c", "shell"));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let after = screen_row_of(&term, "PIN-MARKER").expect("marker still on screen");
    assert_eq!(
        after,
        before,
        "the viewport moved:\n{}",
        buffer_to_string(term.backend().buffer())
    );
}

/// The same pin holds when a whole NEW group opens below the view (after an
/// `edit`/`replace` boundary): content appended at the bottom grows
/// `max_scroll`, and the compensation keeps the marker put.
#[tokio::test]
async fn a_new_group_streaming_in_keeps_the_scrolled_up_viewport() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let tool = |id: &str, name: &str| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: name.into(),
            args: "{}".into(),
            result: String::new(),
            ok: true,
            done: true,
        })
    };
    h.app.push_entry(Entry::assistant("PIN-MARKER"));
    h.app.push_entry(tool("a", "shell"));
    h.app.push_entry(tool("e1", "edit"));
    for i in 0..12 {
        h.app.push_entry(Entry::assistant(format!("filler {i}")));
    }

    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        h.app.max_scroll > 0,
        "the transcript overflows the viewport"
    );

    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let before = screen_row_of(&term, "PIN-MARKER").expect("marker on screen");
    assert!(h.app.scroll_offset > 0, "scrolled up");

    // A new tool call lands after the edit boundary: a brand-new group opens
    // at the bottom of the transcript.
    h.app.push_entry(tool("c", "shell"));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let after = screen_row_of(&term, "PIN-MARKER").expect("marker still on screen");
    assert_eq!(
        after,
        before,
        "the viewport moved:\n{}",
        buffer_to_string(term.backend().buffer())
    );
}

/// The real event stream, not just direct pushes: a turn that calls a tool
/// emits `ToolStart` → `ToolEnd` → `Usage` → `TurnDone` → `Done`, each applied
/// to the app and drawn, exactly as the event loop does. Scrolled up the whole
/// way, the viewport must not move at any step — the tool folds into its
/// summary (constant height) and the closing stats line lands at the bottom.
#[tokio::test]
async fn a_real_tool_round_keeps_the_scrolled_up_viewport() {
    use hrdr_agent::AgentEvent;

    let mut h = Harness::new(vec![
        MockReply::ToolCalls(vec![(
            "shell".to_string(),
            r#"{"command":"echo hi"}"#.to_string(),
        )]),
        MockReply::Text("done".to_string()),
    ])
    .await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::assistant("PIN-MARKER"));
    for i in 0..12 {
        h.app.push_entry(Entry::assistant(format!("filler {i}")));
    }

    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        h.app.max_scroll > 0,
        "the transcript overflows the viewport"
    );
    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let before = screen_row_of(&term, "PIN-MARKER").expect("marker on screen");
    assert!(h.app.scroll_offset > 0, "scrolled up");

    // Launch the turn without draining the channel — the test drives it.
    h.type_str("go");
    h.press(KeyCode::Enter);
    let mut saw_tool = false;
    let mut saw_done = false;
    while !saw_done {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(10), h.rx.recv())
            .await
            .expect("a turn event")
            .expect("channel stays open");
        saw_tool |= matches!(
            msg,
            TurnMsg::Event(AgentEvent::ToolStart { .. })
                | TurnMsg::Event(AgentEvent::ToolEnd { .. })
        );
        saw_done = matches!(msg, TurnMsg::Done(_));
        h.app.on_turn_msg(msg);
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        if let Some(row) = screen_row_of(&term, "PIN-MARKER") {
            assert_eq!(
                row,
                before,
                "the viewport moved:\n{}",
                buffer_to_string(term.backend().buffer())
            );
        }
    }
    assert!(saw_tool, "the turn actually called a tool");
    assert!(!h.app.running(), "the turn finished after Done");
}

/// A run of tool calls groups behind one `{mark} called N tools · ran 2
/// commands · read 1 file` summary line — the only collapsed mode. Clicking
/// the summary renders every call in full; clicking it again folds the group
/// back behind the summary. There is no intermediate one-liner state.
#[tokio::test]
async fn tool_groups_collapse_behind_a_summary_and_expand_on_click() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls -la"}"#.into(),
        result: "RESULT-A".into(),
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "b".into(),
        name: "read".into(),
        args: r#"{"path":"x.rs"}"#.into(),
        result: "RESULT-B".into(),
        ok: true,
        done: true,
    }));

    // Level 0: one summary line — the calls themselves are hidden.
    let screen = h.render();
    assert!(
        screen.contains("ran 1 command · read 1 file"),
        "the summary leads with the per-call sections:\n{screen}"
    );
    assert!(
        !screen.contains("RESULT-A") && !screen.contains("RESULT-B"),
        "no call bodies while collapsed:\n{screen}"
    );

    // Click the summary → fully expanded: every call renders in full.
    let (rect, _) = h.app.tool_hits.first().copied().expect("a tool hit rect");
    click_at(&mut h.app, rect.x + 2, rect.y + 1);
    let screen = h.render();
    assert!(
        screen.contains("RESULT-A") && screen.contains("RESULT-B"),
        "both calls render in full once the group is expanded:\n{screen}"
    );

    // Click the summary again → folded back behind it.
    click_at(&mut h.app, rect.x + 2, rect.y + 1);
    let screen = h.render();
    assert!(
        screen.contains("ran 1 command · read 1 file"),
        "the group folds back behind the summary:\n{screen}"
    );
    assert!(
        !screen.contains("RESULT-A"),
        "the calls hide again:\n{screen}"
    );
}

/// A described shell call shows its description on the header row and folds the
/// raw command behind the call until the call is clicked; a second click folds
/// it back. A call without a description still renders its command inline, and
/// the collapsed group summary is unchanged.
#[tokio::test]
async fn a_described_shell_call_folds_its_command_until_clicked() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls -la","description":"List files"}"#.into(),
        result: "RESULT-A".into(),
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "b".into(),
        name: "shell".into(),
        args: r#"{"command":"echo plain"}"#.into(),
        result: "RESULT-B".into(),
        ok: true,
        done: true,
    }));

    // Collapsed: the group summary stands alone, as before.
    let screen = h.render();
    assert!(
        screen.contains("ran 2 commands"),
        "the collapsed summary is unchanged:\n{screen}"
    );
    assert!(
        !screen.contains("List files") && !screen.contains("ls -la"),
        "no call rows while collapsed:\n{screen}"
    );

    // Expanded: the described call shows its description and not its command;
    // the plain call still shows its command.
    let head = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(head);
    let screen = h.render();
    assert!(
        screen.contains("✓ shell List files"),
        "the description labels the call:\n{screen}"
    );
    assert!(
        !screen.contains("ls -la"),
        "the raw command is folded until the call is opened:\n{screen}"
    );
    assert!(
        screen.contains("RESULT-A"),
        "the result still shows:\n{screen}"
    );
    assert!(
        screen.contains("echo plain"),
        "a shell call without a description keeps its command inline:\n{screen}"
    );

    // Click the call: the raw command opens.
    let row = line_index_of(&screen, "List files").expect("the call's header row");
    click_at(&mut h.app, 2, row);
    let screen = h.render();
    assert!(
        screen.contains("ls -la"),
        "clicking the call opens its command:\n{screen}"
    );

    // Click it again: the command folds back.
    let row = line_index_of(&screen, "List files").expect("the call's header row");
    click_at(&mut h.app, 2, row);
    let screen = h.render();
    assert!(
        !screen.contains("ls -la"),
        "clicking the call again folds its command:\n{screen}"
    );

    // Clicking the group summary while the head call is the described one
    // folds the group rather than toggling that call's command.
    let row = line_index_of(&screen, "ran 2 commands").expect("the group summary row");
    click_at(&mut h.app, 2, row);
    let screen = h.render();
    assert!(
        !h.app.active_tool_group_is_open(head),
        "clicking the summary folds the group"
    );
    assert!(
        screen.contains("ran 2 commands")
            && !screen.contains("List files")
            && !screen.contains("ls -la")
            && !screen.contains("echo plain"),
        "the group folded behind its summary:\n{screen}"
    );
    assert!(
        !h.app.open_entries.contains(&head),
        "the summary click did not toggle the described head call's command"
    );
}

/// `/thinking off` folds the reader's opened thoughts but leaves a described
/// shell call's opened command alone — that fold is not reasoning state.
#[tokio::test]
async fn thinking_off_folds_a_thought_but_keeps_a_described_shell_calls_command_open() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::reasoning("THOUGHT-BODY"));
    let thought_id = h.app.transcript().last().unwrap().id();
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls -la","description":"List files"}"#.into(),
        result: "RESULT-A".into(),
        ok: true,
        done: true,
    }));
    let call_id = h.app.transcript().last().unwrap().id();
    h.app.open_entries.insert(thought_id);
    h.app.open_entries.insert(call_id);
    let head = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(head);

    let screen = h.render();
    assert!(
        screen.contains("THOUGHT-BODY") && screen.contains("ls -la"),
        "both folds start open:\n{screen}"
    );

    h.submit("/thinking off").await;
    let screen = h.render();
    assert!(
        !screen.contains("THOUGHT-BODY"),
        "/thinking off folds the opened thought:\n{screen}"
    );
    assert!(
        screen.contains("ls -la") && screen.contains("List files"),
        "/thinking off leaves the described shell call open:\n{screen}"
    );
    assert!(
        h.app.open_entries.contains(&call_id) && !h.app.open_entries.contains(&thought_id),
        "only the reasoning id left open_entries: {:?}",
        h.app.open_entries
    );
}

/// `/verbose` shows everything, including a described shell call's raw command.
#[tokio::test]
async fn verbose_on_shows_a_described_shell_calls_command() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls -la","description":"List files"}"#.into(),
        result: "RESULT-A".into(),
        ok: true,
        done: true,
    }));
    let screen = h.render();
    assert!(
        !screen.contains("ls -la"),
        "a described call starts folded:\n{screen}"
    );

    h.submit("/verbose on").await;
    let screen = h.render();
    assert!(
        screen.contains("List files") && screen.contains("ls -la"),
        "/verbose shows the described call's command:\n{screen}"
    );
}

/// `edit`/`replace` calls break a tool run — they always render in full — so
/// two tool groups sandwiching one of each stay two groups, with the
/// always-full calls as distinct standalone entries between them:
///
///     summary of 6 calls · edit · replace · summary of 6 calls
///
/// Regression: the groups must not merge across the always-full calls, and the
/// calls must not fold into either group.
#[tokio::test]
async fn edit_and_replace_break_the_group_into_standalone_entries() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let tool = |id: &str, name: &str| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: name.into(),
            args: "{}".into(),
            result: String::new(),
            ok: true,
            done: true,
        })
    };
    for i in 0..6 {
        h.app.push_entry(tool(&format!("a{i}"), "shell"));
    }
    h.app.push_entry(tool("e1", "edit"));
    h.app.push_entry(tool("r1", "replace"));
    for i in 0..6 {
        h.app.push_entry(tool(&format!("b{i}"), "shell"));
    }

    let mut term = Terminal::new(TestBackend::new(60, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);

    let row_of = |needle: &str| -> Vec<u16> {
        (0..24)
            .filter(|&y| {
                (0..59)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .collect()
    };
    let summaries = row_of("ran 6 commands");
    assert_eq!(
        summaries.len(),
        2,
        "one summary per six-call run:\n{screen}"
    );
    let edit = row_of("✓ edit");
    let replace = row_of("✓ replace");
    assert_eq!(
        edit.len(),
        1,
        "the edit renders as its own entry:\n{screen}"
    );
    assert_eq!(
        replace.len(),
        1,
        "the replace renders as its own entry:\n{screen}"
    );
    assert!(
        summaries[0] < edit[0] && edit[0] < replace[0] && replace[0] < summaries[1],
        "summary · edit · replace · summary, in order:\n{screen}"
    );
}

/// Visible entries — a thinking block, the model's output — bound a tool group
/// exactly like an `edit`/`replace` call does; only absorbable (invisible)
/// entries merge a run. So a turn of
///
///     thinking · 6 calls · edit · replace · replace · thinking · output
///
/// renders as thinking, the 6-call summary, the three always-full calls as
/// their own entries, then the closing thinking and the reply.
#[tokio::test]
async fn visible_entries_bound_a_tool_group() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    // Open both thoughts so they render as visible entries — without
    // `/verbose`, which would also expand the tool group and push the summary
    // off a 40-row viewport.
    let tool = |id: &str, name: &str| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: name.into(),
            args: "{}".into(),
            result: String::new(),
            ok: true,
            done: true,
        })
    };
    h.app.push_entry(Entry::reasoning("thinking about it"));
    for i in 0..6 {
        h.app.push_entry(tool(&format!("a{i}"), "shell"));
    }
    h.app.push_entry(tool("e1", "edit"));
    h.app.push_entry(tool("r1", "replace"));
    h.app.push_entry(tool("r2", "replace"));
    h.app.push_entry(Entry::reasoning("thinking again"));
    h.app.push_entry(Entry::assistant("the output"));
    h.app.open_entries.insert(h.app.transcript()[0].id());
    h.app.open_entries.insert(h.app.transcript()[10].id());

    let mut term = Terminal::new(TestBackend::new(60, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);
    let row_of = |needle: &str| -> u16 {
        (0..40)
            .find(|&y| {
                (0..59)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap_or_else(|| panic!("no row containing {needle:?}:\n{screen}"))
    };
    let rows_with = |needle: &str| -> Vec<u16> {
        (0..40)
            .filter(|&y| {
                (0..59)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .collect()
    };
    let replaces = rows_with("✓ replace");
    assert_eq!(
        replaces.len(),
        2,
        "both replace calls render as their own entries:\n{screen}"
    );
    assert_eq!(
        rows_with("ran 6 commands").len(),
        1,
        "the six calls fold into one summary:\n{screen}"
    );
    assert!(
        row_of("thinking about it") < row_of("ran 6 commands")
            && row_of("ran 6 commands") < row_of("✓ edit")
            && row_of("✓ edit") < replaces[0]
            && replaces[0] < replaces[1]
            && replaces[1] < row_of("thinking again")
            && row_of("thinking again") < row_of("the output"),
        "thinking · summary · edit · replace · replace · thinking · output:\n{screen}"
    );
}

/// An opened thought survives scrollback pruning under its stable identity —
/// not folded, and not leaving stale view state that a later Reasoning entry
/// would inherit uninvited. (The 2026-08-06 correctness finding: `thinking_open`
/// was keyed by transcript index while `prune_scrollback` shifted every index.)
#[tokio::test]
async fn opened_thought_survives_scrollback_pruning() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    // A thought opened mid-transcript, at index 400 (the finding's repro).
    for i in 0..400 {
        h.app.push_entry(Entry::assistant(format!("filler {i}")));
    }
    h.app.push_entry(Entry::reasoning("the opened thought"));
    let opened_id = h.app.transcript()[400].id();
    h.app.open_entries.insert(opened_id);
    // Grow past the 500-entry scrollback cap: each push past it evicts the
    // oldest entry, so 8 evictions land and every surviving index shifts down.
    for i in 0..107 {
        h.app.push_entry(Entry::assistant(format!("tail {i}")));
    }
    assert!(
        matches!(h.app.transcript()[392].kind, EntryKind::Reasoning { .. }),
        "the thought survived the pruning at its new index"
    );
    assert!(
        h.app.open_entries.contains(&opened_id),
        "the opened thought stays open: {:?}",
        h.app.open_entries
    );
    assert_eq!(
        h.app.open_entries.len(),
        1,
        "no stale index left behind to open a different entry"
    );
}

/// Pruning the main transcript must not discard expansion state owned by a
/// different pane.
#[tokio::test]
async fn main_scrollback_pruning_preserves_an_open_subagent_thought() {
    let mut h = Harness::new(vec![]).await;
    let sub = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: 1,
        bg_id: None,
        tool_id: Some("call-1".to_string()),
        label: "review".to_string(),
        model: "model".to_string(),
        provider: None,
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: hrdr_agent::AgentUsage::default(),
        events: hrdr_agent::event_log(),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: Some(std::sync::Arc::new(tokio::sync::Mutex::new(sub))),
        mailbox: hrdr_agent::Mailbox::new(),
        running: true,
        compacting: false,
        done: false,
        delivered: false,
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
    });
    h.app.registry.record(
        1,
        &hrdr_agent::AgentEvent::Reasoning("sub-agent thought body".to_string()),
    );
    h.app.registry.record(1, &hrdr_agent::AgentEvent::TurnDone);
    h.app.sync_panes();
    let thought_id = h.app.panes.pane_for(1).unwrap().transcript()[0].id();
    h.app.open_entries.insert(thought_id);

    for i in 0..=h.app.scrollback {
        h.app
            .push_entry(Entry::assistant(format!("main filler {i}")));
    }

    assert!(
        h.app.open_entries.contains(&thought_id),
        "main pruning must not alter another pane's expansion state"
    );
    h.app.focus_pane(hrdr_app::PaneId(1));
    let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
    term.draw(|frame| ui::draw(frame, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("sub-agent thought body"),
        "the opened thought remains expanded after main pruning:\n{screen}"
    );
}

/// Collapsing an expanded tool group by clicking a child call pins the group
/// summary's top row, not the clicked child call's row — pinning to the child
/// row below the summary would slide the viewport down by that gap while
/// scrolled up.
#[tokio::test]
async fn collapsing_a_group_from_a_child_call_pins_the_summary_row() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let tool = |id: &str, result: String| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: "shell".into(),
            args: "{}".into(),
            result,
            ok: true,
            done: true,
        })
    };
    h.app.push_entry(Entry::reasoning("thinking about it"));
    let long = "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\nline 9".to_string();
    h.app.push_entry(tool("a", long.clone()));
    h.app.push_entry(tool("b", long.clone()));
    // Expand the group so every call renders as its own block under the summary.
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);
    let mut term = Terminal::new(TestBackend::new(60, 50)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let head = crate::ui::tool_group_head(h.app.transcript(), 1).unwrap();
    let summary_top = h
        .app
        .tool_hits
        .iter()
        .find(|(_, i)| *i == head)
        .map(|(r, _)| r.y)
        .expect("the group summary has a clickable rect");
    let call_row = h
        .app
        .tool_hits
        .iter()
        .find(|(_, i)| *i == 2)
        .map(|(r, _)| r.y)
        .expect("the child call block has a clickable rect");
    assert!(
        call_row > summary_top,
        "the clicked call sits below the summary — the pin must not use its row"
    );

    h.app.click_transcript(1, call_row);
    assert!(
        h.app.tool_groups.is_empty(),
        "clicking the child call collapses the group"
    );
    assert_eq!(h.app.pending_scroll_entry, Some(head));
    assert_eq!(
        h.app.pending_scroll_row,
        Some(summary_top),
        "the pin row is the summary's top, not the click row below it"
    );
}

fn long_tool_entry(id: &str) -> Entry {
    let long = (1..=12)
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    Entry::now(EntryKind::Tool {
        id: id.into(),
        name: "shell".into(),
        args: "{}".into(),
        result: long,
        ok: true,
        done: true,
    })
}

/// A delegated agent's registry entry, spawned by the `task` call `tool_id`:
/// mid-run when `running`, otherwise finished.
fn subagent_entry(key: u64, tool_id: String, running: bool) -> hrdr_agent::AgentEntry {
    let sub = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    hrdr_agent::AgentEntry {
        key,
        bg_id: None,
        tool_id: Some(tool_id),
        label: "sub".to_string(),
        model: "model".to_string(),
        provider: None,
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: hrdr_agent::AgentUsage::default(),
        events: hrdr_agent::event_log(),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: Some(std::sync::Arc::new(tokio::sync::Mutex::new(sub))),
        mailbox: hrdr_agent::Mailbox::new(),
        running,
        compacting: false,
        done: !running,
        delivered: false,
        pinned: true,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
    }
}

fn register_subagent_with_tool(app: &mut App, key: u64, call_id: &str, result: &str) {
    app.registry
        .register(subagent_entry(key, format!("parent-{call_id}"), false));
    app.registry.record(
        key,
        &hrdr_agent::AgentEvent::ToolStart {
            id: call_id.to_string(),
            name: "shell".to_string(),
            args: "{}".to_string(),
        },
    );
    app.registry.record(
        key,
        &hrdr_agent::AgentEvent::ToolEnd {
            id: call_id.to_string(),
            name: "shell".to_string(),
            result: result.to_string(),
            ok: true,
        },
    );
    app.registry.record(key, &hrdr_agent::AgentEvent::TurnDone);
    app.sync_panes();
}

/// Clicking a stale out-of-bounds `tool_hits` entry or a shifted non-tool entry
/// must be ignored without panicking or leaving a pending scroll pin.
#[tokio::test]
async fn stale_out_of_bounds_hits_are_ignored_without_pinning_scroll() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::assistant("only entry"));
    h.render();
    let area = h.app.transcript_rect;
    let col = area.x;
    let row = area.y;
    let hit_rect = super::HitRect {
        x: area.x,
        y: row,
        w: area.w.max(10),
        h: 1,
    };

    h.app.tool_hits = vec![(hit_rect, h.app.transcript().len() + 1)];
    h.app.row_hits.clear();
    h.app.pending_scroll_entry = None;
    h.app.pending_scroll_row = None;
    click_at(&mut h.app, col, row);
    assert_eq!(h.app.pending_scroll_entry, None);
    assert_eq!(h.app.pending_scroll_row, None);
    assert!(h.app.tool_groups.is_empty());
    assert!(h.app.open_entries.is_empty());

    // Shifted index landing in-bounds on plain assistant text must not pin scroll either.
    h.app.row_hits.clear();
    h.app.tool_hits = vec![(hit_rect, 0)];
    click_at(&mut h.app, col, row);
    assert_eq!(h.app.pending_scroll_entry, None);
    assert_eq!(h.app.pending_scroll_row, None);
}

/// Evicting entries from the main transcript invalidates prior hit coordinates
/// when main is active, while leaving an active sub-agent pane's hits intact.
#[tokio::test]
async fn prune_scrollback_clears_hits_only_when_main_is_active() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::assistant("oldest"));
    h.app.push_entry(long_tool_entry("first"));
    h.app.push_entry(long_tool_entry("second"));
    let first_id = h.app.active_tool_entry("first");
    h.app.active_tool_groups_mut().insert(first_id);
    h.render_h(50);

    let (summary_rect, _) = h.app.tool_hits.first().copied().expect("summary hit");
    let (call_rect, _) = h
        .app
        .tool_hits
        .iter()
        .find(|(_, idx)| *idx == 2)
        .copied()
        .expect("call hit");
    let click_col = h.app.transcript_rect.x;

    // Force `"oldest"` out so surviving indices shift down.
    h.app.scrollback = 3;
    h.app.push_entry(Entry::assistant("newest"));
    assert!(h.app.tool_hits.is_empty());
    assert!(h.app.row_hits.is_empty());

    click_at(&mut h.app, click_col, call_rect.y);
    assert!(h.app.active_tool_group_is_open(first_id));
    click_at(&mut h.app, click_col, summary_rect.y);
    assert!(h.app.active_tool_group_is_open(first_id));
    assert_eq!(h.app.pending_scroll_entry, None);

    // Pruning main while a sub-agent pane is active must preserve the sub-agent's hits.
    let sub_key = h.app.registry.next_id();
    register_subagent_with_tool(&mut h.app, sub_key, "sub-call", "ok");
    h.app.focus_pane(hrdr_app::PaneId(sub_key));
    h.render_h(50);
    let sub_hits: Vec<_> = h
        .app
        .tool_hits
        .iter()
        .map(|(r, idx)| ((r.x, r.y, r.w, r.h), *idx))
        .collect();
    assert!(!sub_hits.is_empty());

    h.app.scrollback = 1;
    h.app.push_entry(Entry::assistant("main overflow"));
    let after_hits: Vec<_> = h
        .app
        .tool_hits
        .iter()
        .map(|(r, idx)| ((r.x, r.y, r.w, r.h), *idx))
        .collect();
    assert_eq!(after_hits, sub_hits);
}

/// Clearing the main transcript drops hit maps and any pending scroll pin.
#[tokio::test]
async fn clear_transcript_clears_stale_hits_before_next_draw() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(long_tool_entry("first"));
    let first_id = h.app.active_tool_entry("first");
    h.app.active_tool_groups_mut().insert(first_id);
    h.render_h(50);

    let (summary_rect, _) = h.app.tool_hits.first().copied().expect("summary hit");
    let (call_rect, _) = h.app.tool_hits.last().copied().expect("call hit");
    let click_col = h.app.transcript_rect.x;
    click_at(&mut h.app, click_col, call_rect.y);
    assert!(h.app.pending_scroll_entry.is_some());
    assert!(h.app.pending_scroll_row.is_some());

    h.app.clear_transcript();
    assert!(h.app.tool_hits.is_empty());
    assert!(h.app.row_hits.is_empty());
    assert_eq!(h.app.pending_scroll_entry, None);
    assert_eq!(h.app.pending_scroll_row, None);

    click_at(&mut h.app, click_col, summary_rect.y);
    assert_eq!(h.app.pending_scroll_entry, None);
}

/// Switching panes clears hit maps so a click before the next draw cannot hit
/// an unrelated entry in the newly focused pane.
#[tokio::test]
async fn focus_pane_clears_stale_hits_before_next_draw() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(long_tool_entry("main-call"));
    let sub_key = h.app.registry.next_id();
    register_subagent_with_tool(&mut h.app, sub_key, "sub-call", "sub-out");

    h.render_h(50);
    let (summary_rect, _) = h.app.tool_hits.first().copied().expect("main summary hit");
    let click_col = h.app.transcript_rect.x;
    assert!(!h.app.row_hits.is_empty(), "switcher populates row_hits");

    h.app.focus_pane(hrdr_app::PaneId(sub_key));
    assert!(h.app.tool_hits.is_empty());
    assert!(h.app.row_hits.is_empty());

    let sub_tool_id = h.app.active_tool_entry("sub-call");
    click_at(&mut h.app, click_col, summary_rect.y);
    assert!(!h.app.active_tool_group_is_open(sub_tool_id));
    assert_eq!(h.app.pending_scroll_entry, None);

    h.render_h(50);
    assert!(!h.app.tool_hits.is_empty());
    h.app.focus_pane(hrdr_app::PaneId::MAIN);
    assert!(h.app.tool_hits.is_empty());
    assert!(h.app.row_hits.is_empty());
}

/// Replacing the session via `apply_session` clears hit maps before the next draw.
#[tokio::test]
async fn apply_session_clears_stale_hits_before_next_draw() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(long_tool_entry("old-a"));
    h.app.push_entry(long_tool_entry("old-b"));
    let old_head = h.app.active_tool_entry("old-a");
    h.app.active_tool_groups_mut().insert(old_head);
    h.render_h(50);

    let (summary_rect, _) = h.app.tool_hits.first().copied().expect("summary hit");
    let click_col = h.app.transcript_rect.x;
    assert!(h.app.tool_hits.len() >= 2);

    let mut next_state = hrdr_app::SessionState {
        model: "local://test-model".parse().unwrap(),
        cwd: h.app.tools_cwd().display().to_string(),
        ..Default::default()
    };
    next_state.transcript.push(long_tool_entry("new-a"));
    let new_head = next_state.transcript[0].id();

    h.app
        .apply_session("resumed".to_string(), hrdr_app::Session::new(next_state));
    assert!(h.app.tool_hits.is_empty());
    assert!(h.app.row_hits.is_empty());

    click_at(&mut h.app, click_col, summary_rect.y);
    assert!(!h.app.active_tool_group_is_open(new_head));
    assert_eq!(h.app.pending_scroll_entry, None);
}

/// Dropping the active sub-agent pane during `sync_panes` falls back to main
/// and clears stale hits from the vanished pane.
#[tokio::test]
async fn sync_panes_clears_stale_hits_when_active_pane_falls_back_to_main() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(long_tool_entry("main-call"));
    let main_tool_id = h.app.active_tool_entry("main-call");

    let sub_key = h.app.registry.next_id();
    register_subagent_with_tool(&mut h.app, sub_key, "sub-call", "sub-out");
    h.app.focus_pane(hrdr_app::PaneId(sub_key));
    h.render_h(50);

    let (summary_rect, _) = h.app.tool_hits.first().copied().expect("sub summary hit");
    let click_col = h.app.transcript_rect.x;
    assert!(!h.app.row_hits.is_empty());

    h.app.registry.with(|v| v.retain(|e| e.key != sub_key));
    h.app.sync_panes();
    assert_eq!(h.app.panes.active(), hrdr_app::PaneId::MAIN);
    assert!(h.app.tool_hits.is_empty());
    assert!(h.app.row_hits.is_empty());

    click_at(&mut h.app, click_col, summary_rect.y);
    assert!(!h.app.active_tool_group_is_open(main_tool_id));
    assert_eq!(h.app.pending_scroll_entry, None);
}

/// Tool-only turns leave an empty assistant marker in the transcript; the
/// marker renders nothing, so the tool runs on either side of it merge into
/// one group — 3 + 2 + 6 calls become a single `ran 7 commands · read 4
/// files` summary rather than three. Only an `edit`/`replace` (or a visible
/// entry) breaks a run, and the absorbed turn markers keep their `#N
/// assistant` `/goto` labels at their transcript positions when the group is
/// expanded.
#[tokio::test]
async fn tool_runs_merge_across_invisible_turn_markers() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let tool = |id: &str, name: &str| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: name.into(),
            args: "{}".into(),
            result: format!("result-{id}"),
            ok: true,
            done: true,
        })
    };
    // Round 1: 1 shell + 2 reads; round 2: 1 shell + 1 read; round 3:
    // 5 shells + 1 read — 11 calls, 7 commands, 4 files, in the user's
    // exact mix, with an empty assistant turn between the rounds.
    for (id, name) in [("a0", "shell"), ("a1", "read"), ("a2", "read")] {
        h.app.push_entry(tool(id, name));
    }
    h.app.push_entry(Entry::assistant(""));
    for (id, name) in [("b0", "shell"), ("b1", "read")] {
        h.app.push_entry(tool(id, name));
    }
    h.app.push_entry(Entry::assistant(""));
    for (id, name) in [
        ("c0", "shell"),
        ("c1", "shell"),
        ("c2", "shell"),
        ("c3", "shell"),
        ("c4", "shell"),
        ("c5", "read"),
    ] {
        h.app.push_entry(tool(id, name));
    }

    // Collapsed: one merged summary, with the runs' own counts gone.
    let screen = h.render();
    assert!(
        screen.contains("ran 7 commands · read 4 files"),
        "the three runs merge into one summary:\n{screen}"
    );
    for split in ["ran 3 commands", "ran 2 commands", "ran 6 commands"] {
        assert!(
            !screen.contains(split),
            "no per-run summary {split:?}:\n{screen}"
        );
    }

    // Expanded: every call renders inside the group, in order — the turn
    // markers between the rounds render nothing of their own now.
    h.app.verbose = true;
    let mut term = Terminal::new(TestBackend::new(60, 120)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);
    let row_of = |needle: &str| -> u16 {
        (0..120)
            .find(|&y| {
                (0..59)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap_or_else(|| panic!("no row containing {needle:?}:\n{screen}"))
    };
    assert!(
        screen.contains("result-a0") && screen.contains("result-c5"),
        "every call renders:\n{screen}"
    );
    // The runs' calls stay in order across the invisible turn markers.
    assert!(
        row_of("result-a2") < row_of("result-b0") && row_of("result-b1") < row_of("result-c0"),
        "each round's calls stay in order:\n{screen}"
    );
    assert!(
        !screen.contains("assistant"),
        "the turn markers render nothing:\n{screen}"
    );
}

/// Expanding or collapsing a tool group while following the newest output must
/// not scroll away from the bottom: the view is already pinned there, and
/// there's nothing to keep in place. (The summary is the only group toggle —
/// clicking a call toggles just that call — so the group must stay in view for
/// the collapse half.)
#[tokio::test]
async fn collapsing_while_following_stays_at_the_bottom() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    // Filler so the transcript overflows the viewport — "following" is real.
    for i in 0..8 {
        h.app
            .push_entry(Entry::assistant(format!("filler {i}\nline\nline\nline")));
    }
    let tool = |id: &str| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: "shell".into(),
            args: "{}".into(),
            result: String::new(),
            ok: true,
            done: true,
        })
    };
    // The group sits at the bottom; its expanded calls fit, so the summary
    // stays on screen while following.
    h.app.push_entry(tool("a"));
    h.app.push_entry(tool("b"));

    let mut term = Terminal::new(TestBackend::new(40, 16)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert_eq!(h.app.scroll_offset, 0, "following the newest output");

    // Expand, then fold it back — either way the view stays pinned to the
    // bottom.
    let (rect, _) = h.app.tool_hits.first().copied().expect("a tool hit rect");
    click_at(&mut h.app, 2, rect.y);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert_eq!(h.app.scroll_offset, 0, "still following after expanding");
    let (rect, _) = h.app.tool_hits.first().copied().expect("a tool hit rect");
    click_at(&mut h.app, 2, rect.y);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert_eq!(h.app.scroll_offset, 0, "still following after collapsing");
}

/// A tinted block at the end of the scrollback gets the same blank row it would
/// get before another tinted block, so it doesn't butt up against the input.
#[tokio::test]
async fn a_trailing_tinted_block_ends_with_a_blank_row() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("go"));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "c1".into(),
        name: "shell".into(),
        args: "{}".into(),
        result: "res".into(),
        ok: true,
        done: true, // the result row is the layout anchor below
    }));
    // The lone call collapses behind its summary; fan it out so its box — the
    // surface these background assertions check — renders.
    let entry = h.app.active_tool_entry("c1");
    h.app.active_tool_groups_mut().insert(entry);

    let mut term = Terminal::new(TestBackend::new(40, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);

    let last_content = (0..h.app.transcript_height)
        .rev()
        .find(|&y| {
            (0..39)
                .filter_map(|x| {
                    buf.cell(Position::new(x, y))
                        .map(|c| c.symbol().to_string())
                })
                .collect::<String>()
                .contains("res")
        })
        .expect("tool output rendered");
    let bg_at = |y: u16| buf.cell(Position::new(2, y)).unwrap().bg;

    // The box carries its own bottom padding — one blank row on the tool
    // background — and the section's page-background pad closes the scrollback
    // after it, so the tinted surface never butts up against the input.
    assert_eq!(
        bg_at(last_content + 1),
        h.app.theme.user_bg,
        "the box's own bottom pad:\n{screen}"
    );
    assert_eq!(
        bg_at(last_content + 2),
        Color::Reset,
        "a blank row closes the scrollback:\n{screen}"
    );
}

/// The input pane is borderless, on the user prompt's background, with one blank
/// row above and below and two columns either side — the same chrome a
/// transcript block wears.
#[tokio::test]
async fn the_input_pane_matches_the_user_prompt_block() {
    let mut h = Harness::new(vec![]).await;
    h.type_str("hello world");

    let mut term = Terminal::new(TestBackend::new(50, 26)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);

    let row = |y: u16| -> String {
        (0..50)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let text_y = (0..26)
        .find(|&y| row(y).contains("hello world"))
        .expect("the draft renders");
    let bg_at = |x: u16, y: u16| buf.cell(Position::new(x, y)).unwrap().bg;

    // No border glyphs anywhere on the pane.
    for y in text_y - 1..=text_y + 1 {
        let r = row(y);
        for ch in ['┌', '┐', '└', '┘', '│', '─'] {
            assert!(!r.contains(ch), "border glyph {ch:?} on row {y}:\n{screen}");
        }
    }

    // The prompt's background, across the full width and the padding rows.
    for x in [0, 2, 49] {
        for y in [text_y - 1, text_y, text_y + 1] {
            assert_eq!(bg_at(x, y), h.app.theme.user_bg, "({x},{y}):\n{screen}");
        }
    }
    // One blank row above and below the text.
    assert_eq!(without_bar(&row(text_y - 1)), "", "top padding:\n{screen}");
    assert_eq!(
        without_bar(&row(text_y + 1)),
        "",
        "bottom padding:\n{screen}"
    );
    // The bar, then the remaining padding column, then the text.
    assert!(
        row(text_y).starts_with(&format!("{}{}hello world", crate::ui::BORDER_BAR, " ")),
        "{screen}"
    );

    // A blank row separates the tinted pane from the chrome below it.
    let below = row(text_y + 2);
    assert_eq!(below.trim(), "", "blank row below the input:\n{screen}");
    assert_eq!(
        bg_at(2, text_y + 2),
        Color::Reset,
        "and it is not tinted:\n{screen}"
    );

    // Nothing below the pane but the status bar: the footer row is gone, so the
    // editor's mode and the draft size no longer render anywhere.
    assert!(!screen.contains("[TEXT]"), "no mode footer:\n{screen}");
    assert!(!screen.contains("11 ch"), "no draft-size footer:\n{screen}");
}

/// Your place in a conversation, and the message you were half-way through typing
/// to it, belong to *that* conversation. Glancing at the main agent and coming
/// back must leave both exactly as they were.
#[tokio::test]
async fn switching_agents_keeps_each_ones_place_and_draft() {
    let mut h = Harness::new(vec![]).await;
    let sub = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: 1,
        bg_id: None,
        tool_id: Some("call-1".to_string()),
        label: "explore".to_string(),
        model: "haiku".to_string(),
        provider: None,
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: hrdr_agent::AgentUsage::default(),
        events: hrdr_agent::event_log(),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: Some(std::sync::Arc::new(tokio::sync::Mutex::new(sub))),
        mailbox: hrdr_agent::Mailbox::new(),
        running: true,
        compacting: false,
        done: false,
        delivered: false,
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
    });
    h.app.sync_panes();

    // Half-write a message to main, and scroll back through its transcript.
    h.type_str("a thought for main");
    h.app.scroll_offset = 12;

    // Go to the sub-agent: a different conversation, so a clean box and its own
    // place — not main's leftovers.
    h.app.focus_pane(hrdr_app::PaneId(1));
    assert_eq!(
        h.app.editor.content(),
        "",
        "the sub-agent's box starts empty"
    );
    assert_eq!(h.app.scroll_offset, 0);

    // Half-write something to the sub-agent, and scroll its transcript.
    h.type_str("wait, check auth");
    h.app.scroll_offset = 5;

    // Back to main: its draft and its place are exactly where we left them.
    h.app.focus_pane(hrdr_app::PaneId::MAIN);
    assert_eq!(h.app.editor.content(), "a thought for main");
    assert_eq!(h.app.scroll_offset, 12, "main's place is kept");

    // And back to the sub-agent: so are its.
    h.app.focus_pane(hrdr_app::PaneId(1));
    assert_eq!(
        h.app.editor.content(),
        "wait, check auth",
        "what you were typing to a sub-agent survives a glance at main"
    );
    assert_eq!(h.app.scroll_offset, 5, "and so does your place in it");
}

/// The input box talks to whichever agent is on screen. On a sub-agent's pane a
/// message steers *that* sub-agent — it goes into the very queue its `run` is
/// draining — and is shown in its transcript. The main agent's conversation is not
/// touched: a side-conversation stays on the side.
#[tokio::test]
async fn the_input_box_routes_to_the_focused_agent() {
    let mut h = Harness::new(vec![]).await;

    let sub = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    let mailbox = hrdr_agent::Mailbox::new();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: 1,
        bg_id: None,
        tool_id: Some("call-1".to_string()),
        label: "explore".to_string(),
        model: "haiku".to_string(),
        provider: None,
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: hrdr_agent::AgentUsage::default(),
        events: hrdr_agent::event_log(),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: Some(std::sync::Arc::new(tokio::sync::Mutex::new(sub))),
        mailbox: mailbox.clone(),
        // Mid-turn: a message must be delivered as steering, not a new turn.
        running: true,
        compacting: false,
        done: false,
        delivered: false,
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
    });
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(1));

    let main_before = h.app.transcript().len();
    h.submit("check the auth module too").await;

    // It reached the sub-agent's steering queue — the one its `run` drains.
    let steered: Vec<String> = mailbox
        .snapshot()
        .iter()
        .map(|envelope| envelope.body.display.clone())
        .collect();
    assert_eq!(
        steered,
        vec!["check the auth module too".to_string()],
        "the message steers the agent being viewed"
    );

    // It shows in that agent's transcript when the agent *takes* it — the same rule
    // the main agent follows (`AgentEvent::Steered` is emitted as the message enters
    // the conversation, so the transcript's order matches the model's view). Here
    // that is the agent's own record; replay it as `run` would on its next round.
    h.app.registry.record(
        1,
        &hrdr_agent::AgentEvent::Steered("check the auth module too".to_string()),
    );
    h.app.sync_panes();
    let sub_pane = h
        .app
        .panes
        .subs()
        .iter()
        .find(|p| p.id == hrdr_app::PaneId(1))
        .unwrap();
    assert!(
        sub_pane
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t == "check the auth module too")),
        "the sub-agent's transcript records what you said to it"
    );

    // …and nowhere near the main conversation.
    assert_eq!(
        h.app.transcript().len(),
        main_before,
        "a side-conversation does not enter the main agent's transcript"
    );
    assert!(!h.app.running(), "and it did not start a main-agent turn");
}

/// The agent list switches the view. It lists **main first** (so there is always a
/// way back) and then each live sub-agent; clicking a row makes that agent the one
/// on screen. The sub-agent's transcript is self-contained: it renders only while
/// that agent is active, and never bleeds into the parent's `task` block, which
/// records *what was delegated* rather than replaying the work.
#[tokio::test]
async fn the_agent_list_switches_the_focused_agent() {
    let mut h = Harness::new(vec![]).await;
    h.app.state_mut().name = "my session".to_string();

    // With nothing delegated there is only the main agent, so no list at all.
    assert!(
        !h.app.panes.show_switcher(),
        "a fresh session shows no list"
    );

    // Delegate: the parent's `agent` block, and a live sub-agent behind it.
    h.app
        .push_entry(Entry::tool_running("call-1", "agent", "{}"));
    let sub = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: 1,
        bg_id: None,
        tool_id: Some("call-1".to_string()),
        label: "explore".to_string(),
        model: "haiku".to_string(),
        provider: Some("claude".to_string()),
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: hrdr_agent::AgentUsage::default(),
        events: hrdr_agent::event_log(),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: Some(std::sync::Arc::new(tokio::sync::Mutex::new(sub))),
        mailbox: hrdr_agent::Mailbox::new(),
        running: true,
        compacting: false,
        done: false,
        delivered: false,
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
    });

    // Its output arrives as ToolOutput on the `task` call that spawned it.
    // The sub-agent works. It records what it emits on its own entry — that record
    // is what its pane is built from, so it does not matter whether anyone was
    // watching (or even whether the pane existed) while it ran.
    h.app.registry.record(
        1,
        &hrdr_agent::AgentEvent::Text("reading the codebase".to_string()),
    );
    // The parent also sees the blocking call's flattened output. It must be
    // dropped, not folded in twice.
    h.app.apply_event(hrdr_agent::AgentEvent::ToolOutput {
        id: "call-1".to_string(),
        chunk: "reading the codebase".to_string(),
    });

    let mut term = Terminal::new(TestBackend::new(70, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    let row_of = |screen: &str, needle: &str| -> Option<u16> {
        screen
            .lines()
            .position(|l| l.contains(needle))
            .map(|y| y as u16)
    };

    // The list appeared, main first, and the sub-agent is on it.
    assert!(h.app.panes.show_switcher(), "delegating brings the list up");
    let main_y = row_of(&screen, "· main").expect("main is listed");
    let sub_y = row_of(&screen, "explore").expect("the sub-agent is listed");
    assert!(
        main_y < sub_y,
        "main is first — it is the way back:\n{screen}"
    );

    // We are still on main, and the sub-agent's work is NOT in its transcript.
    assert!(h.app.panes.active().is_main());
    assert!(
        !screen.contains("reading the codebase"),
        "a sub-agent's output does not bleed into the parent's view:\n{screen}"
    );

    // Click the sub-agent's row: the view switches to it, and now its transcript
    // is what renders. The list rides in the transcript, so its rows answer to a
    // click — press and release — not to the press alone.
    click_at(&mut h.app, 3, sub_y);
    assert_eq!(h.app.panes.active(), hrdr_app::PaneId(1));

    h.app.logo_visible = true;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        !h.app.logo_visible,
        "switching panes clears main's logo visibility"
    );
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("reading the codebase"),
        "the sub-agent's own transcript renders when it is the active agent:\n{screen}"
    );
    assert_eq!(
        h.app
            .panes
            .subs()
            .iter()
            .flat_map(|p| p.transcript())
            .filter(|e| matches!(&e.kind, EntryKind::Assistant(s) if s == "reading the codebase"))
            .count(),
        1,
        "its work is folded in once — from its own record, not also from the \
         parent's flattened copy of it"
    );

    // Click main's row to come back.
    let main_y = row_of(&screen, "· main").expect("main is still listed");
    click_at(&mut h.app, 3, main_y);
    assert!(h.app.panes.active().is_main(), "main is always reachable");
}

/// The status bar describes **the agent you are looking at**: its model, its
/// provider, its context gauge, its tokens. A sub-agent runs on its own model
/// against its own window and bills its own tokens, so a bar that always reported
/// the main agent's figures was describing a conversation that wasn't on screen.
///
/// And because the bar reads the same state `/model` writes, `/model` on a
/// sub-agent's view switches *that* agent and the bar shows it — one piece of
/// state, not a display copy.
#[tokio::test]
async fn the_status_bar_and_model_command_follow_the_agent_on_screen() {
    // It picks a model below (`apply_model_choice_for_test` → `apply_choice`), which
    // records the last-used identity — never into the developer's real store.
    let _data_home = isolated_data_home();
    let mut h = Harness::native().await;
    h.app.state_mut().usage = hrdr_app::SessionUsage {
        tokens_in: 5_000,
        last_prompt_tokens: Some(5_000),
        last_completion_tokens: Some(10),
        context_window: Some(200_000),
        ..Default::default()
    };
    // The main agent is an entry in the registry like any other, and its pane is
    // rebuilt from that entry every frame. The *counters* are seeded here; what the
    // agent is running on is published by the agent itself — so the bar cannot show
    // a model the agent is not on.
    h.app.publish_main_agent();
    {
        let mut a = h.app.agent.lock().await;
        // One call: the model and the provider it is served by arrive together.
        a.set_model_ref("claude://opus".parse().unwrap()).unwrap();
        a.set_context_window(Some(200_000));
    }

    let sub = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: 1,
        bg_id: None,
        tool_id: Some("call-1".to_string()),
        label: "explore".to_string(),
        model: "qwen3".to_string(),
        provider: Some("local".to_string()),
        base_url: "http://127.0.0.1:8080/v1".to_string(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        // A small local window, most of it already used — nothing like the
        // parent's.
        usage: hrdr_agent::AgentUsage {
            tokens_in: 40_000,
            tokens_out: 2_000,
            last_prompt_tokens: Some(40_000),
            last_completion_tokens: Some(120),
            context_window: Some(64_000),
            cost_usd: 0.0,
            cost_partial: false,
            ..Default::default()
        },
        events: hrdr_agent::event_log(),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: Some(std::sync::Arc::new(tokio::sync::Mutex::new(sub))),
        mailbox: hrdr_agent::Mailbox::new(),
        running: false,
        compacting: false,
        done: true,
        delivered: false,
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
    });

    let mut term = Terminal::new(TestBackend::new(100, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("claude://opus") && screen.contains("200.0k"),
        "on main, the bar shows the main agent's model and window:\n{screen}"
    );

    // Switch to the sub-agent: the bar switches with it.
    h.app.focus_pane(hrdr_app::PaneId(1));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("local://qwen3"),
        "the bar shows the sub-agent's provider://model:\n{screen}"
    );
    assert!(
        screen.contains("64.0k") && !screen.contains("200.0k"),
        "and *its* context window, not the parent's:\n{screen}"
    );
    assert!(
        screen.contains("↑40.0k") && screen.contains("↓2.0k"),
        "and its own token counters:\n{screen}"
    );

    // Picking a model in `/model` now means "switch the model of *this* agent" —
    // the same path the picker's confirm takes.
    h.app
        .apply_model_choice_for_test("openai", "gpt-5", Some(400_000));
    h.settle_switch().await;
    assert_eq!(
        h.app.active_model_ref(),
        "openai://gpt-5".parse().unwrap(),
        "/model switched the agent on screen — provider and model together"
    );
    assert_eq!(
        h.app.registry.with(|v| v
            .iter()
            .find(|e| e.key == 1)
            .map(|e| e.model.clone())
            .unwrap()),
        "gpt-5",
        "the switch lands on the registry — the pane is rebuilt from it every \
         frame, so a pane-only write would be silently undone"
    );
    assert_eq!(
        h.app.state().model.model(),
        "opus",
        "and the main agent is left alone"
    );

    // The bar follows it immediately, window and all.
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("openai://gpt-5") && screen.contains("400.0k"),
        "the bar shows the newly-chosen model and its window:\n{screen}"
    );

    // Coming back to main restores main's chrome.
    h.app.focus_pane(hrdr_app::PaneId::MAIN);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("claude://opus"),
        "back on main, the bar is main's again:\n{screen}"
    );
}

/// An **empty** turn — the kind a `!command`'s output or a finished background task
/// rides in on — carries no message of its own, so it must not mint a session named
/// after one.
///
/// Regression: `launch_turn("")` reserved a session id, which seeds the saved mirror
/// with `Message::user("")`. `is_saveable()` sees a user message and writes the file;
/// under `session_naming = "msg"` that blank first message is the name — so running
/// `!ls` as the first thing in a fresh project left a `session.json` whose opening
/// turn is empty.
#[tokio::test]
async fn an_empty_turn_does_not_mint_a_blank_session() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    assert!(h.app.state().id.is_none(), "nothing saved yet");

    // What the background wake does once a `!command` ends: the delivery is
    // already in the agent's history, and an empty turn hands it to the model.
    h.app.reserve_session_id("");
    assert!(
        h.app.state().id.is_none(),
        "an empty turn reserves no session"
    );
    assert!(
        h.app.state().messages.is_empty(),
        "and seeds no blank user message into the saved conversation"
    );

    // A real message still does, exactly as before.
    h.app.reserve_session_id("read the config");
    assert!(h.app.state().id.is_some(), "a real turn reserves one");
}

/// `reserve_session_id` claims the session id on the caller's thread — so the
/// sub-agent transcript dir is named before the turn runs — but writes the
/// file off-thread, so the first Enter no longer blocks the UI on the disk
/// (the mint is synchronous; the serialize + two-fsync write is not). The
/// write still lands, and under the CURRENT cwd's slug, not the empty one a
/// brand-new state carries.
#[tokio::test]
async fn reserve_session_id_defers_the_first_write_off_thread() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;

    h.app.reserve_session_id("first message");
    let id = h
        .app
        .state()
        .id
        .clone()
        .expect("the id is claimed synchronously");
    // The write is off-thread; wait for it to land before reading the file.
    h.app.await_saves().await.expect("saves should succeed");
    let loaded = hrdr_app::Session::load(&h.app.current_cwd(), &id, true)
        .expect("session file written after the deferred save");
    assert_eq!(
        loaded
            .state
            .messages
            .first()
            .and_then(|m| m.content.as_deref()),
        Some("first message"),
        "the seeded mirror round-trips"
    );
}

#[tokio::test]
async fn done_reasserts_the_durable_session_id_after_a_busy_refresh() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;

    // The reservation refreshes the durable id while a turn owns the agent mutex,
    // so `with_agent` must skip it rather than waiting on the running turn.
    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app.reserve_session_id("keep this conversation together");
    let id = h
        .app
        .state()
        .id
        .clone()
        .expect("reservation assigned a durable session id");
    assert_ne!(
        guard.session_id(),
        id,
        "the busy refresh leaves the agent on its construction id"
    );
    drop(guard);

    // A queued steer can launch another turn immediately from `Done`; its request
    // must see the durable id rather than the stale construction id.
    h.app.registry.enqueue(
        hrdr_agent::MAIN_KEY,
        hrdr_agent::Envelope::user(hrdr_agent::Steer::plain("continue")),
    );
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.app.on_turn_msg(TurnMsg::Done(None));

    assert_eq!(
        h.app.agent.lock().await.session_id(),
        id,
        "Done repairs the skipped refresh before launching queued steering"
    );
}

/// A detached sub-agent that finishes while nothing is running wakes the model:
/// an empty turn spawns, and `Agent::run` folds the result into the conversation
/// before its first request. The user never has to type to collect it.
#[tokio::test]
async fn a_finished_background_task_wakes_an_idle_model() {
    let mut h = Harness::new(vec![]).await;
    let task = |done: bool, delivered: bool, cancelled: bool| hrdr_tools::BackgroundTask {
        id: 1,
        tool_id: Some("call-1".into()),
        label: "explore".into(),
        log: "↳ task#1".into(),
        done,
        result: done.then(|| "found it".to_string()),
        delivered,
        cancelled,
        ..Default::default()
    };

    // Still running: nothing to deliver.
    *h.app.background_tasks.lock().unwrap() = vec![task(false, false, false)];
    h.app.maybe_deliver_background();
    assert!(!h.app.running(), "an unfinished task doesn't wake anything");

    // Finished, but a turn is already in flight — it will drain at its next
    // request, so don't spawn a second turn on top of it.
    *h.app.background_tasks.lock().unwrap() = vec![task(true, false, false)];
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.app.maybe_deliver_background();
    h.app.registry.end_turn(hrdr_agent::MAIN_KEY);

    // Already delivered: nothing to do (and no wake-up loop).
    *h.app.background_tasks.lock().unwrap() = vec![task(true, true, false)];
    h.app.maybe_deliver_background();
    assert!(!h.app.running(), "a delivered result doesn't wake anything");

    // Cancelled (`task_cancel` writes done + cancelled): the turn it would
    // spawn has nothing to deliver — it must not wake the model either.
    *h.app.background_tasks.lock().unwrap() = vec![task(true, false, true)];
    h.app.maybe_deliver_background();
    assert!(
        !h.app.running(),
        "a cancelled watch/task doesn't wake anything"
    );

    // Finished, undelivered, idle: the model is woken with an empty turn — no
    // user message of its own is added to the transcript.
    *h.app.background_tasks.lock().unwrap() = vec![task(true, false, false)];
    let before = h.app.transcript().len();
    h.app.maybe_deliver_background();
    assert!(h.app.running(), "the model was woken");
    assert_eq!(
        h.app.transcript().len(),
        before,
        "the wake-up turn adds no user message"
    );
}

/// A steered continuation puts the row back **in flight**: `done` is clear for
/// the new stretch while the answer the earlier one produced is still owed. That
/// owed report is exactly what the idle wake is for — the model is woken and folds
/// it into the conversation, instead of the report waiting for the next prompt.
#[tokio::test]
async fn an_owed_report_wakes_the_model_while_the_run_is_in_flight() {
    let mut h = Harness::new(vec![MockReply::Text("ready".to_string())]).await;
    *h.app.background_tasks.lock().unwrap() = vec![hrdr_tools::BackgroundTask {
        id: 1,
        kind: hrdr_tools::BackgroundKind::Task,
        tool_id: Some("call-1".into()),
        label: "explore".into(),
        log: "↳ task#1".into(),
        done: false,
        result: Some("found it".to_string()),
        delivered: false,
        ..Default::default()
    }];

    h.app.maybe_deliver_background();
    assert!(
        h.app.running(),
        "an owed report wakes the model even with the run back in flight"
    );
    h.pump().await;

    let messages = h.app.agent.try_lock().expect("idle").messages_owned();
    assert!(
        messages
            .iter()
            .any(|m| m.content.as_deref().is_some_and(|c| c.contains("found it"))),
        "the owed report reached the conversation"
    );
}

/// A pending message renders as a tinted block, with a blank row between its
/// text and the `Queued` badge that closes it.
#[tokio::test]
async fn the_queued_badge_sits_below_a_blank_row() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("hold this thought");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.pending().len(), 1, "the message is pending");

    let mut term = Terminal::new(TestBackend::new(50, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);
    // Columns 0..49: the last one is the transcript's scrollbar, not content.
    let row = |y: u16| -> String {
        (0..49)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };

    let text_y = (0..24)
        .find(|&y| row(y).contains("hold this thought"))
        .expect("the pending message renders");
    let badge_y = (0..24)
        .find(|&y| row(y).contains("Queued"))
        .expect("the badge renders");

    assert_eq!(
        badge_y,
        text_y + 2,
        "one row between the text and the badge"
    );
    let gap = row(text_y + 1);
    assert_eq!(without_bar(&gap), "", "and it is blank:\n{screen}");
    // Inside the block, so it carries the block's own background.
    assert_eq!(
        buf.cell(Position::new(2, text_y + 1)).unwrap().bg,
        h.app.theme.user_bg,
        "the blank row is inside the block:\n{screen}"
    );
}

/// The todo panel wears the input pane's chrome — no border, the prompt's
/// background, two columns of padding either side and a blank row above and
/// below — differing only in the color of its left rule, which is green.
#[tokio::test]
async fn the_todo_panel_matches_the_input_pane_but_for_a_green_rule() {
    let mut h = Harness::new(vec![]).await;
    *h.app.todos.lock().unwrap() = vec![
        hrdr_agent::Todo {
            content: "ship it".to_string(),
            id: 0,
            status: "in_progress".to_string(),
            evidence: None,
            waits_on: None,
        },
        hrdr_agent::Todo {
            content: "wait here".to_string(),
            id: 0,
            status: "pending".to_string(),
            evidence: None,
            waits_on: None,
        },
        hrdr_agent::Todo {
            content: "landed".to_string(),
            id: 0,
            status: "completed".to_string(),
            evidence: None,
            waits_on: None,
        },
        hrdr_agent::Todo {
            content: "skip it".to_string(),
            id: 0,
            status: "cancelled".to_string(),
            evidence: None,
            waits_on: None,
        },
    ];

    let mut term = Terminal::new(TestBackend::new(50, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);
    let row = |y: u16| -> String {
        (0..50)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let cell = |x: u16, y: u16| buf.cell(Position::new(x, y)).unwrap().clone();

    let text_y = (0..24)
        .find(|&y| row(y).contains("ship it"))
        .expect("the todo renders");

    // No border glyphs, and no title, anywhere on the panel. (The last column
    // is the transcript's scrollbar, which is not the panel's chrome.)
    for y in text_y - 1..=text_y + 1 {
        let r: String = row(y).chars().take(49).collect();
        for ch in ['┌', '┐', '└', '┘', '│', '─'] {
            assert!(!r.contains(ch), "border glyph {ch:?} on row {y}:\n{screen}");
        }
    }
    assert!(!screen.contains("todos"), "no title:\n{screen}");

    // The prompt's background across the block's width, on the padding rows too.
    // The last column is the transcript's scrollbar gutter — the panel is a
    // block in the scrollback now, so it stops where every other block does.
    for x in [0, 2, 48] {
        for y in [text_y - 1, text_y, text_y + 1] {
            assert_eq!(cell(x, y).bg, h.app.theme.user_bg, "({x},{y}):\n{screen}");
        }
    }
    // One blank row above and below the panel content. (Dropping the last
    // column drops the transcript's scrollbar, which paints over every row.)
    let panel_row = |y: u16| -> String { row(y).chars().take(49).collect() };
    let last_text_y = text_y + 2;
    assert_eq!(
        without_bar(&panel_row(text_y - 1)),
        "",
        "top padding:\n{screen}"
    );
    assert_eq!(
        without_bar(&panel_row(last_text_y + 1)),
        "",
        "bottom padding:\n{screen}"
    );

    // The rule, then the rest of the left padding, then the content. The
    // status mark leads — the in_progress marker is a braille spinner frame —
    // before the item's stable `#N` reference.
    let first_row = row(text_y);
    assert!(
        first_row.starts_with(crate::ui::BORDER_BAR) && first_row.contains(" #0 ship it"),
        "{screen}"
    );
    assert!(
        screen.contains("  #0 wait here"),
        "pending marker: {screen}"
    );
    // The two finished tasks are folded away behind one row.
    assert!(
        !screen.contains("landed"),
        "completed tasks are hidden: {screen}"
    );
    assert!(!screen.contains("skip it"), "cancelled ones too: {screen}");
    assert!(
        screen.contains("▸ 2 finished — click to show"),
        "the panel offers them: {screen}"
    );
    // Green, where the input pane's is the prompt's mauve.
    for y in text_y - 1..=text_y + 1 {
        assert_eq!(cell(0, y).symbol(), crate::ui::BORDER_BAR, "{screen}");
        assert_eq!(cell(0, y).fg, h.app.theme.success, "green rule:\n{screen}");
    }
    assert_ne!(
        h.app.theme.success, h.app.theme.prompt_border,
        "the two rules are told apart by color"
    );
}

/// Every live panel carries a blank row above itself, so it never butts up
/// Finished tasks are folded away behind the panel's last row, and clicking
/// that row unfolds them — the panel is about what is left, but what was done is
/// still in the list until it ages out.
#[tokio::test]
async fn clicking_the_finished_row_unfolds_the_done_todos() {
    let mut h = Harness::new(vec![]).await;
    *h.app.todos.lock().unwrap() = vec![
        hrdr_agent::Todo {
            content: "ship it".to_string(),
            id: 0,
            status: "in_progress".to_string(),
            evidence: None,
            waits_on: None,
        },
        hrdr_agent::Todo {
            content: "landed".to_string(),
            id: 0,
            status: "completed".to_string(),
            evidence: None,
            waits_on: None,
        },
    ];

    let mut term = Terminal::new(TestBackend::new(50, 24)).unwrap();
    let draw = |h: &mut Harness, term: &mut Terminal<TestBackend>| -> String {
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        buffer_to_string(term.backend().buffer())
    };

    let screen = draw(&mut h, &mut term);
    assert!(!screen.contains("landed"), "folded away:\n{screen}");
    let toggle_y = (0..24)
        .find(|&y| {
            screen
                .lines()
                .nth(y as usize)
                .is_some_and(|l| l.contains("1 finished"))
        })
        .expect("the panel offers the finished task");

    // The row is a click target that rides in the transcript, like a tool block.
    click_at(&mut h.app, 4, toggle_y);
    assert!(h.app.show_done_todos, "the click unfolded them");
    let screen = draw(&mut h, &mut term);
    assert!(
        screen.contains("✓ #") && screen.contains("landed"),
        "now shown:\n{screen}"
    );
    assert!(
        screen.contains("▾ 1 finished — click to hide"),
        "and the row folds them back:\n{screen}"
    );

    click_at(&mut h.app, 4, toggle_y);
    let screen = draw(&mut h, &mut term);
    assert!(!h.app.show_done_todos, "clicking again folds them");
    assert!(!screen.contains("landed"), "hidden again:\n{screen}");
}

/// Active tasks past the panel's cap fold behind a `more` row instead of being
/// silently dropped: the first five are shown, the rest are one click away, and
/// the finished count keeps its own row.
#[tokio::test]
async fn the_todo_panel_pages_active_tasks_behind_a_more_row() {
    let mut h = Harness::new(vec![]).await;
    let mut todos: Vec<hrdr_agent::Todo> = (1..=7)
        .map(|id| hrdr_agent::Todo {
            content: format!("task {id}"),
            id,
            status: "pending".to_string(),
            evidence: None,
            waits_on: None,
        })
        .collect();
    todos.push(hrdr_agent::Todo {
        content: "landed".to_string(),
        id: 8,
        status: "completed".to_string(),
        evidence: None,
        waits_on: None,
    });
    todos.push(hrdr_agent::Todo {
        content: "dropped".to_string(),
        id: 9,
        status: "cancelled".to_string(),
        evidence: None,
        waits_on: None,
    });
    *h.app.todos.lock().unwrap() = todos;

    let mut term = Terminal::new(TestBackend::new(50, 30)).unwrap();
    let draw = |h: &mut Harness, term: &mut Terminal<TestBackend>| -> String {
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        buffer_to_string(term.backend().buffer())
    };
    let row_of = |screen: &str, needle: &str| -> u16 {
        (0..30)
            .find(|&y| {
                screen
                    .lines()
                    .nth(y as usize)
                    .is_some_and(|l| l.contains(needle))
            })
            .unwrap_or_else(|| panic!("{needle} missing:\n{screen}"))
    };

    let screen = draw(&mut h, &mut term);
    for id in 1..=5 {
        assert!(
            screen.contains(&format!("task {id}")),
            "task {id} is on the first page:\n{screen}"
        );
    }
    assert!(!screen.contains("task 6"), "the rest is folded:\n{screen}");
    assert!(!screen.contains("task 7"), "the rest is folded:\n{screen}");
    assert!(
        !screen.contains("landed"),
        "finished tasks stay folded:\n{screen}"
    );
    let more_y = row_of(&screen, "▸ 2 more — click to show");
    let fold_y = row_of(&screen, "▸ 2 finished — click to show");
    assert!(
        more_y < fold_y,
        "the more row sits with the active tasks:\n{screen}"
    );

    click_at(&mut h.app, 4, more_y);
    assert!(h.app.show_all_todos, "the click revealed the rest");
    let screen = draw(&mut h, &mut term);
    assert!(
        screen.contains("task 6") && screen.contains("task 7"),
        "every active row is shown:\n{screen}"
    );
    assert!(
        screen.contains("▾ show less — click to hide"),
        "and the row folds them back:\n{screen}"
    );

    let hide_y = row_of(&screen, "show less");
    click_at(&mut h.app, 4, hide_y);
    assert!(!h.app.show_all_todos, "clicking again folds them back");
    let screen = draw(&mut h, &mut term);
    assert!(
        !screen.contains("task 6") && !screen.contains("task 7"),
        "every revealed row is hidden again:\n{screen}"
    );
    assert!(
        screen.contains("▸ 2 more — click to show"),
        "the more count is back:\n{screen}"
    );
}

/// The panel's page size is a config item, not a constant: with the cap set to
/// 2, five active tasks show two rows and a `3 more` row. The shipped default of
/// 5 would have shown all five, so this only passes on the configured value.
#[tokio::test]
async fn a_configured_todo_panel_cap_pages_the_active_rows() {
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| ui.todo_panel_max_items = 2,
    )
    .await;
    *h.app.todos.lock().unwrap() = (1..=5)
        .map(|id| hrdr_agent::Todo {
            content: format!("task {id}"),
            id,
            status: "pending".to_string(),
            evidence: None,
            waits_on: None,
        })
        .collect();

    assert_eq!(h.app.todo_panel_max_items, 2, "the configured cap landed");
    let screen = h.render();
    for id in 1..=2 {
        assert!(
            screen.contains(&format!("task {id}")),
            "task {id} is on the page:\n{screen}"
        );
    }
    for id in 3..=5 {
        assert!(
            !screen.contains(&format!("task {id}")),
            "task {id} is folded behind the more row:\n{screen}"
        );
    }
    assert!(
        screen.contains("▸ 3 more — click to show"),
        "the rest is counted against the configured cap:\n{screen}"
    );
}

/// A goal row, a paged `more` row and the finished fold row each publish their
/// hit on the row they are drawn on: the coordinates are what a click toggles.
#[tokio::test]
async fn panel_rows_publish_hits_on_the_rows_they_render() {
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| ui.todo_panel_max_items = 2,
    )
    .await;
    *h.app.goal.lock().unwrap() = Some(hrdr_agent::Goal::new("keep releases green".to_string()));
    let mut todos: Vec<hrdr_agent::Todo> = (1..=3)
        .map(|id| hrdr_agent::Todo {
            content: format!("task {id}"),
            id,
            status: "pending".to_string(),
            evidence: None,
            waits_on: None,
        })
        .collect();
    todos.push(hrdr_agent::Todo {
        content: "landed".to_string(),
        id: 4,
        status: "completed".to_string(),
        evidence: None,
        waits_on: None,
    });
    *h.app.todos.lock().unwrap() = todos;

    let screen = h.render();
    let line_at = |y: u16| -> &str {
        screen
            .lines()
            .nth(y as usize)
            .unwrap_or_else(|| panic!("row {y} is off screen:\n{screen}"))
    };
    let y_for = |hit: crate::ui::RowHit| -> u16 {
        h.app
            .row_hits
            .iter()
            .find(|(_, published)| *published == hit)
            .map(|(rect, _)| rect.y)
            .unwrap_or_else(|| panic!("{hit:?} published no hit:\n{screen}"))
    };

    let goal_y = y_for(crate::ui::RowHit::ShowGoal);
    let more_y = y_for(crate::ui::RowHit::ToggleAllTodos);
    let done_y = y_for(crate::ui::RowHit::ToggleDoneTodos);
    assert!(
        line_at(goal_y).contains("○ /goal active"),
        "ShowGoal lands on the goal row: {:?}",
        line_at(goal_y)
    );
    assert!(
        line_at(more_y).contains("▸ 1 more — click to show"),
        "ToggleAllTodos lands on the more row: {:?}",
        line_at(more_y)
    );
    assert!(
        line_at(done_y).contains("▸ 1 finished — click to show"),
        "ToggleDoneTodos lands on the finished fold row: {:?}",
        line_at(done_y)
    );
    assert!(
        goal_y < more_y && more_y < done_y,
        "the rows keep their panel order: goal {goal_y}, more {more_y}, finished {done_y}"
    );
    assert_eq!(
        h.app.row_hits.len(),
        3,
        "only the panel's own rows are clickable here"
    );
}

/// Unfolding the finished row shows every finished task — completed first,
/// then cancelled — so the row's count and the rows under it always agree, even
/// past what used to be the panel's line cap.
#[tokio::test]
async fn unfolding_finished_tasks_shows_all_of_them_in_order() {
    let mut h = Harness::new(vec![]).await;
    let mut todos: Vec<hrdr_agent::Todo> = (1..=6)
        .map(|id| hrdr_agent::Todo {
            content: format!("done {id}"),
            id,
            status: "completed".to_string(),
            evidence: None,
            waits_on: None,
        })
        .collect();
    for (id, content) in [(7, "dropped 1"), (8, "dropped 2")] {
        todos.push(hrdr_agent::Todo {
            content: content.to_string(),
            id,
            status: "cancelled".to_string(),
            evidence: None,
            waits_on: None,
        });
    }
    *h.app.todos.lock().unwrap() = todos;

    let mut term = Terminal::new(TestBackend::new(50, 30)).unwrap();
    let draw = |h: &mut Harness, term: &mut Terminal<TestBackend>| -> String {
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        buffer_to_string(term.backend().buffer())
    };
    let row_of = |screen: &str, needle: &str| -> u16 {
        (0..30)
            .find(|&y| {
                screen
                    .lines()
                    .nth(y as usize)
                    .is_some_and(|l| l.contains(needle))
            })
            .unwrap_or_else(|| panic!("{needle} missing:\n{screen}"))
    };

    let screen = draw(&mut h, &mut term);
    assert!(
        screen.contains("▸ 8 finished — click to show"),
        "the whole count is offered:\n{screen}"
    );
    assert!(!screen.contains("done 1"), "folded away:\n{screen}");

    let fold_y = row_of(&screen, "8 finished");
    click_at(&mut h.app, 4, fold_y);
    assert!(h.app.show_done_todos, "the fold row toggled");
    let screen = draw(&mut h, &mut term);
    for id in 1..=6 {
        assert!(
            screen.contains(&format!("done {id}")),
            "completed task {id} is shown:\n{screen}"
        );
    }
    assert!(
        screen.contains("dropped 1") && screen.contains("dropped 2"),
        "cancelled tasks are shown too:\n{screen}"
    );
    assert!(
        row_of(&screen, "done 6") < row_of(&screen, "dropped 1"),
        "completed rows come before cancelled ones:\n{screen}"
    );
}

/// The panel's order is in_progress, pending, completed, cancelled — a
/// cancelled item that arrived before a completed one still renders after it.
#[tokio::test]
async fn the_todo_panel_orders_completed_before_cancelled() {
    let mut h = Harness::new(vec![]).await;
    *h.app.todos.lock().unwrap() = vec![
        hrdr_agent::Todo {
            content: "dropped".to_string(),
            id: 1,
            status: "cancelled".to_string(),
            evidence: None,
            waits_on: None,
        },
        hrdr_agent::Todo {
            content: "landed".to_string(),
            id: 2,
            status: "completed".to_string(),
            evidence: None,
            waits_on: None,
        },
        hrdr_agent::Todo {
            content: "wait here".to_string(),
            id: 3,
            status: "pending".to_string(),
            evidence: None,
            waits_on: None,
        },
        hrdr_agent::Todo {
            content: "ship it".to_string(),
            id: 4,
            status: "in_progress".to_string(),
            evidence: None,
            waits_on: None,
        },
    ];
    h.app.show_done_todos = true;

    let mut term = Terminal::new(TestBackend::new(50, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    let row_of = |needle: &str| -> u16 {
        (0..30)
            .find(|&y| {
                screen
                    .lines()
                    .nth(y as usize)
                    .is_some_and(|l| l.contains(needle))
            })
            .unwrap_or_else(|| panic!("{needle} missing:\n{screen}"))
    };
    let ship = row_of("ship it");
    let wait = row_of("wait here");
    let landed = row_of("landed");
    let dropped = row_of("dropped");
    assert!(
        ship < wait && wait < landed && landed < dropped,
        "in_progress < pending < completed < cancelled:\n{screen}"
    );
}

/// The goal row and the finished-fold row are separate click targets, and the
/// fold row stays on its own index while the panel grows above it — the
/// interaction the compact goal row could have broken.
#[tokio::test]
async fn the_goal_row_and_the_finished_row_are_separate_click_targets() {
    let mut h = Harness::new(vec![]).await;
    *h.app.goal.lock().unwrap() = Some(hrdr_agent::Goal::new("keep releases green".to_string()));
    *h.app.todos.lock().unwrap() = vec![
        hrdr_agent::Todo {
            content: "ship it".to_string(),
            id: 0,
            status: "in_progress".to_string(),
            evidence: None,
            waits_on: None,
        },
        hrdr_agent::Todo {
            content: "landed".to_string(),
            id: 0,
            status: "completed".to_string(),
            evidence: None,
            waits_on: None,
        },
    ];

    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    let draw = |h: &mut Harness, term: &mut Terminal<TestBackend>| -> String {
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        buffer_to_string(term.backend().buffer())
    };
    let row_of = |screen: &str, needle: &str| -> u16 {
        (0..30)
            .find(|&y| {
                screen
                    .lines()
                    .nth(y as usize)
                    .is_some_and(|l| l.contains(needle))
            })
            .unwrap_or_else(|| panic!("{needle} missing:\n{screen}"))
    };

    let screen = draw(&mut h, &mut term);
    let goal_y = row_of(&screen, "○ /goal active");
    let fold_y = row_of(&screen, "1 finished");
    assert!(goal_y < fold_y, "the goal row leads:\n{screen}");

    click_at(&mut h.app, 4, goal_y);
    let popup = h.app.popup.as_ref().expect("the goal popup is open");
    assert!(popup.text.contains("keep releases green"), "{}", popup.text);
    h.app.popup = None;

    // The fold row, one line lower in the same panel, still unfolds.
    click_at(&mut h.app, 4, fold_y);
    assert!(h.app.show_done_todos, "the fold row toggled");
    let screen = draw(&mut h, &mut term);
    assert!(
        screen.contains("landed"),
        "the done task is shown:\n{screen}"
    );

    // With the done task shown the fold row moves down one body index; it must
    // still close what it opened.
    let fold_y = row_of(&screen, "finished — click to hide");
    click_at(&mut h.app, 4, fold_y);
    assert!(
        !h.app.show_done_todos,
        "the fold row still toggles when grown"
    );
    let screen = draw(&mut h, &mut term);
    assert!(!screen.contains("landed"), "{screen}");

    // And the goal row still opens the popup with the panel grown.
    let goal_y = row_of(&screen, "○ /goal active");
    click_at(&mut h.app, 4, goal_y);
    let popup = h.app.popup.as_ref().expect("the goal popup still opens");
    assert!(popup.text.contains("keep releases green"), "{}", popup.text);
}

/// Panel rows are truncated, not wrapped: at a narrow width a wrapped row would
/// push every click target below it one line off.
#[tokio::test]
async fn a_narrow_panel_truncates_rows_so_the_fold_row_still_clicks() {
    let mut h = Harness::new(vec![]).await;
    *h.app.goal.lock().unwrap() = Some(hrdr_agent::Goal::new("first".to_string()));
    *h.app.todos.lock().unwrap() = vec![
        hrdr_agent::Todo {
            // Twelve chars, twenty-four display columns: truncating by chars
            // would leave it too wide, it would wrap, and the fold hit below
            // would land on the wrong line.
            content: "这是一段很长的中文文本哈".to_string(),
            id: 0,
            status: "in_progress".to_string(),
            evidence: None,
            waits_on: None,
        },
        hrdr_agent::Todo {
            content: "landed".to_string(),
            id: 0,
            status: "completed".to_string(),
            evidence: None,
            waits_on: None,
        },
    ];

    let mut term = Terminal::new(TestBackend::new(18, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());

    let goal_y = (0..24)
        .find(|&y| {
            screen
                .lines()
                .nth(y as usize)
                .is_some_and(|l| l.contains("/goal act"))
        })
        .unwrap_or_else(|| panic!("goal row missing:\n{screen}"));
    assert!(
        !screen.contains("×3"),
        "the count is truncated with the row, not wrapped onto a second line:\n{screen}"
    );
    let fold_y = (0..24)
        .find(|&y| {
            screen
                .lines()
                .nth(y as usize)
                .is_some_and(|l| l.contains("1 finished"))
        })
        .unwrap_or_else(|| panic!("fold row missing:\n{screen}"));
    assert!(fold_y > goal_y, "{screen}");

    click_at(&mut h.app, 2, fold_y);
    assert!(
        h.app.show_done_todos,
        "the fold row's hit is on the row it is drawn on:\n{screen}"
    );
}

/// Every live panel carries a blank row above itself, so it never butts up
/// against the block before it (the scrollback's last block no longer trails
/// one) — and that row costs nothing when the panel isn't rendered.
#[tokio::test]
async fn each_panel_owns_a_blank_row_above_it() {
    let mut h = Harness::new(vec![]).await;
    // Overflow the transcript so its last block runs up to whatever is below.
    for i in 0..40 {
        h.app.push_entry(Entry::system(format!("filler {i}")));
    }

    let mut term = Terminal::new(TestBackend::new(50, 24)).unwrap();
    let draw = |h: &mut Harness, term: &mut Terminal<TestBackend>| -> Vec<String> {
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        let buf = term.backend().buffer();
        (0..24)
            .map(|y| {
                // Without the last column: the transcript's scrollbar paints
                // there, and it is not part of any block.
                (0..49)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect()
            })
            .collect()
    };
    let tinted_at = |h: &Harness, term: &Terminal<TestBackend>, y: u16| -> bool {
        term.backend()
            .buffer()
            .cell(Position::new(2, y))
            .unwrap()
            .bg
            == h.app.theme.user_bg
    };

    // No panel: the transcript's filler runs right down to the input's own gap.
    let rows = draw(&mut h, &mut term);
    assert!(
        rows.iter().all(|r| !r.contains("ship it")),
        "no todo panel yet"
    );

    // With todos, the panel's first row is preceded by a blank, untinted row.
    *h.app.todos.lock().unwrap() = vec![hrdr_agent::Todo {
        content: "ship it".to_string(),
        id: 0,
        status: "in_progress".to_string(),
        evidence: None,
        waits_on: None,
    }];
    let rows = draw(&mut h, &mut term);
    let text_y = rows
        .iter()
        .position(|r| r.contains("ship it"))
        .expect("the todo renders") as u16;
    // text_y − 1 is the panel's tinted top pad; the row above it is the spacer.
    let spacer_y = text_y - 2;
    assert!(
        tinted_at(&h, &term, text_y - 1),
        "the panel's top pad:\n{}",
        rows.join("\n")
    );
    assert_eq!(
        rows[spacer_y as usize].trim(),
        "",
        "blank spacer above the panel:\n{}",
        rows.join("\n")
    );
    assert!(
        !tinted_at(&h, &term, spacer_y),
        "the spacer is not the panel's own padding:\n{}",
        rows.join("\n")
    );
    // The spacer is the layout's, not the panel's: dropping it would put the
    // panel's tinted pad directly under the transcript's last row.
    assert!(
        rows[spacer_y as usize - 1].contains("filler") || !tinted_at(&h, &term, spacer_y - 1),
        "the transcript, or its block's own bottom pad, sits above the spacer:\n{}",
        rows.join("\n")
    );
}

/// Exactly one untinted row separates the scrollback from the input pane, even
/// when a tinted block (a user prompt) runs right up to the bottom of it.
///
/// The blank belongs to the layout, not to the block: `flush` no longer trails a
/// separator after the last block, so two tinted surfaces can't merge into one
/// slab and an untinted one can't leave a two-row hole.
#[tokio::test]
async fn one_blank_row_separates_the_scrollback_from_the_input() {
    for last_is_tinted in [true, false] {
        let mut h = Harness::new(vec![]).await;
        // Overflow the transcript so its final block reaches the input pane.
        for i in 0..40 {
            h.app.push_entry(Entry::system(format!("filler {i}")));
        }
        if last_is_tinted {
            h.app.push_entry(Entry::user("prompt"));
        } else {
            h.app.push_entry(Entry::assistant("output"));
        }
        h.type_str("draft");

        let mut term = Terminal::new(TestBackend::new(50, 20)).unwrap();
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        let buf = term.backend().buffer();
        let screen = buffer_to_string(buf);
        let row = |y: u16| -> String {
            (0..50)
                .filter_map(|x| {
                    buf.cell(Position::new(x, y))
                        .map(|c| c.symbol().to_string())
                })
                .collect()
        };
        // Column 2 is inside every block's padding, past the `┃` bar at column 0.
        let bg_at = |y: u16| buf.cell(Position::new(2, y)).unwrap().bg;

        let draft_y = (0..20)
            .find(|&y| row(y).contains("draft"))
            .expect("the draft renders");
        // The pane's own top pad is tinted; above it must sit exactly one blank,
        // untinted row, and above that the transcript's last row.
        let gap_y = draft_y - 2;
        assert_eq!(
            bg_at(draft_y - 1),
            h.app.theme.user_bg,
            "the input's top pad ({last_is_tinted}):\n{screen}"
        );
        assert_eq!(
            row(gap_y).trim(),
            "",
            "the gap row is blank ({last_is_tinted}):\n{screen}"
        );
        assert_eq!(
            bg_at(gap_y),
            Color::Reset,
            "the gap row is untinted ({last_is_tinted}):\n{screen}"
        );
        // And it is the *only* one: the transcript's last row is the block's own
        // bottom pad, tinted when the block is.
        let want = if last_is_tinted {
            h.app.theme.user_bg
        } else {
            Color::Reset
        };
        assert_eq!(
            bg_at(gap_y - 1),
            want,
            "the transcript's last row is the block's bottom pad ({last_is_tinted}):\n{screen}"
        );
    }
}

/// Two scroll buttons — "↓ Press END ↓" and "↑ Press HOME ↑" — float side by
/// side two rows above the input pane when scrolled up, and click to the newest
/// output / the top of the session respectively.
#[tokio::test]
async fn the_scroll_buttons_float_above_the_input_and_are_clickable() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let mut h = Harness::new(vec![]).await;
    for i in 0..30 {
        h.app.push_entry(Entry::system(format!("filler {i}")));
    }
    h.type_str("draft");

    let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        h.app.end_button.is_none() && h.app.home_button.is_none(),
        "no buttons while following"
    );

    // Scroll up: both buttons appear.
    h.app.scroll_offset = 5;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let end = h.app.end_button.expect("the END button is drawn");
    let home = h.app.home_button.expect("the HOME button is drawn");
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);

    // Read only a button's own columns — the rest of the row is transcript.
    let label = |rect: crate::app::HitRect| -> String {
        (rect.x..rect.x + rect.w)
            .filter_map(|x| {
                buf.cell(Position::new(x, rect.y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let end_label = label(end);
    let end_trimmed = end_label.trim();
    assert!(
        end_trimmed.starts_with('↓') && end_trimmed.ends_with('↓'),
        "END arrows: {end_label:?}\n{screen}"
    );
    assert!(end_trimmed.contains("Press END"), "{screen}");
    let home_label = label(home);
    let home_trimmed = home_label.trim();
    assert!(
        home_trimmed.starts_with('↑') && home_trimmed.ends_with('↑'),
        "HOME arrows: {home_label:?}\n{screen}"
    );
    assert!(home_trimmed.contains("Press HOME"), "{screen}");
    // Side by side: HOME sits to the right of END, on the same row.
    assert_eq!(end.y, home.y, "same row:\n{screen}");
    assert!(home.x >= end.x + end.w, "HOME right of END:\n{screen}");

    // Directly above the input pane, on the layout's spacer row — close enough
    // to read as part of the input, without covering the pane itself.
    let pane_top = (0..20)
        .find(|&y| buf.cell(Position::new(2, y)).unwrap().bg == h.app.theme.user_bg)
        .expect("the input pane renders");
    assert_eq!(end.y + 1, pane_top, "one row above the pane:\n{screen}");

    // Clicking HOME jumps to the top of the session.
    h.app.on_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: home.x + 1,
        row: home.y,
        modifiers: crossterm::event::KeyModifiers::empty(),
    });
    assert_eq!(
        h.app.scroll_offset, h.app.max_scroll,
        "the HOME click jumped to the top"
    );

    // Clicking END resumes following the newest output.
    h.app.on_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: end.x + 1,
        row: end.y,
        modifiers: crossterm::event::KeyModifiers::empty(),
    });
    assert_eq!(h.app.scroll_offset, 0, "the END click resumed following");
}

/// Compaction is the one loader that shows in normal mode: nothing else on
/// screen says the conversation is being summarized, so its indicator is not
/// gated behind `/verbose` the way the inference loader is.
#[tokio::test]
async fn the_compacting_indicator_shows_even_in_normal_mode() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .registry
        .update(hrdr_agent::MAIN_KEY, |e| e.compacting = true);

    let mut term = Terminal::new(TestBackend::new(60, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("compacting context — summarizing the conversation"),
        "the compacting indicator shows without /verbose:\n{screen}"
    );

    // With compaction over, the inference loader is still verbose-only.
    h.app
        .registry
        .update(hrdr_agent::MAIN_KEY, |e| e.compacting = false);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        !screen.contains("inferring") && !screen.contains("generating"),
        "the inference loader stays verbose-only:\n{screen}"
    );
}

/// The loader sits exactly one blank row off the surface above it, whether
/// that surface is tinted (a user prompt) or untinted (an assistant reply).
/// Its separator is conditional on the block above — an untinted block's own
/// bottom pad already is the blank row, so the loader never stacks a second
/// one under it.
#[tokio::test]
async fn the_loader_is_one_blank_row_off_the_block_above() {
    // Draw and count the blank rows between the last transcript block's content
    // and the loader's first non-empty line (columns skip the scrollbar).
    let blanks_above = |h: &mut Harness| -> (u16, u16) {
        let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        let buf = term.backend().buffer();
        let row_at = |y: u16| -> String {
            (0..59)
                .filter_map(|x| {
                    buf.cell(Position::new(x, y))
                        .map(|c| c.symbol().to_string())
                })
                .collect()
        };
        let y = (0..30u16)
            .find(|&y| row_at(y).contains("inferring"))
            .expect("the loader renders");
        let blanks = (0..y)
            .rev()
            .take_while(|&by| row_at(by).trim().is_empty())
            .count() as u16;
        (y, blanks)
    };

    // Tinted above: the user prompt's solid pad, then the loader's separator.
    let mut h = Harness::new(vec![]).await;
    h.app.push_entry(Entry::user("the prompt"));
    h.app.verbose = true;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    let (y_tinted, blanks_tinted) = blanks_above(&mut h);

    // Untinted above: the assistant reply's own blank bottom pad.
    let mut h = Harness::new(vec![]).await;
    h.app.push_entry(Entry::assistant("the reply"));
    h.app.verbose = true;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    let (y_untinted, blanks_untinted) = blanks_above(&mut h);

    assert_eq!(
        blanks_tinted, 1,
        "one blank under a tinted block (loader at row {y_tinted})"
    );
    assert_eq!(
        blanks_untinted, 1,
        "one blank under an untinted block (loader at row {y_untinted})"
    );
}

/// The loader tracks the *model*, not the turn: it hides while the model's tool
/// calls run, because the model is idle then — and its clock stops with it, so a
/// slow tool doesn't inflate the turn's reported inference time.
#[tokio::test]
async fn the_loader_stops_while_the_models_tools_run() {
    use hrdr_agent::AgentEvent;

    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.app.resume_inference_for_test();
    // The clock is the *agent's*, kept on its registry entry — the main agent's is
    // read exactly the way a sub-agent's is.
    let turn = |h: &Harness| {
        h.app
            .registry
            .turn(hrdr_agent::MAIN_KEY)
            .expect("the session's agent is in the registry")
    };
    assert!(turn(&h).inferring(), "the model works as the turn opens");

    // A tool round opens: the model handed off and is now idle.
    h.inject(AgentEvent::ToolStart {
        id: "a".into(),
        name: "shell".into(),
        args: "{}".into(),
    });
    h.inject(AgentEvent::ToolStart {
        id: "b".into(),
        name: "shell".into(),
        args: "{}".into(),
    });
    assert!(!turn(&h).inferring(), "idle while its tools run");
    let frozen = turn(&h).infer_elapsed();

    let mut term = Terminal::new(TestBackend::new(60, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        !screen.contains("inferring") && !screen.contains("generating"),
        "no loader while tools run:\n{screen}"
    );
    // The clock is frozen: the banked time doesn't advance across a pause.
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert_eq!(turn(&h).infer_elapsed(), frozen, "the clock stopped");

    // One of two tools returning is not enough — the model is still waiting.
    let end = |id: &str| AgentEvent::ToolEnd {
        id: id.into(),
        name: "shell".into(),
        result: "ok".into(),
        ok: true,
    };
    h.inject(end("a"));
    assert!(
        !turn(&h).inferring(),
        "one tool of two is still outstanding"
    );

    // The last one hands control back: the model works again, and the clock runs.
    h.inject(end("b"));
    assert!(turn(&h).inferring(), "the model resumed");
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert!(turn(&h).infer_elapsed() > frozen, "the clock restarted");

    // The turn ends: the model stops, whatever was in flight.
    h.app.on_turn_msg(TurnMsg::Done(None));
    assert!(!turn(&h).inferring(), "the turn is over");
}

/// The loader belongs to **the agent on screen**. A turn is per agent, so its
/// clock is per agent: a sub-agent working shows *its* loader, and the main agent
/// working while you read a sub-agent shows none.
///
/// Regression: the loader was driven by the main agent's clock whichever agent was
/// being viewed — so a sub-agent's pane claimed to be "generating" the main agent's
/// tokens, and a sub-agent grinding away under an idle main agent showed nothing.
#[tokio::test]
async fn the_loader_belongs_to_the_agent_on_screen() {
    let mut h = Harness::new(vec![]).await;
    h.app.verbose = true; // the loader is verbose-only chrome; this test is about it
    let sub = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: 1,
        bg_id: None,
        tool_id: Some("call-1".to_string()),
        label: "explore".to_string(),
        model: "haiku".to_string(),
        provider: None,
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: hrdr_agent::AgentUsage::default(),
        events: hrdr_agent::event_log(),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: Some(std::sync::Arc::new(tokio::sync::Mutex::new(sub))),
        mailbox: hrdr_agent::Mailbox::new(),
        running: true,
        compacting: false,
        done: false,
        delivered: false,
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
    });

    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();

    // The sub-agent is working; the main agent is idle. On main: no loader — it is
    // not the main agent that is busy.
    h.app.registry.begin_turn(1);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        !screen.contains("inferring") && !screen.contains("generating"),
        "the main agent is idle, so its view shows no loader:\n{screen}"
    );

    // Switch to the sub-agent: the loader is there, running *its* clock.
    h.app.focus_pane(hrdr_app::PaneId(1));
    h.app
        .registry
        .record(1, &hrdr_agent::AgentEvent::Text("looking".into()));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("generating"),
        "the agent on screen is working, so its loader shows:\n{screen}"
    );

    // Its tool runs: the model is idle, so the loader hides — its own pane, its own
    // clock.
    h.app.registry.record(
        1,
        &hrdr_agent::AgentEvent::ToolStart {
            id: "t1".into(),
            name: "grep".into(),
            args: "{}".into(),
        },
    );
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        !screen.contains("inferring") && !screen.contains("generating"),
        "no loader while the agent's own tool runs:\n{screen}"
    );
}

/// The loader closes the transcript while a turn runs: it is the last thing in
/// the scrollback — below the todo panel, above the input — with a blank row
/// above it, and it scrolls with everything else instead of holding a row of
/// every frame for itself.
#[tokio::test]
async fn the_generating_line_closes_the_transcript() {
    let mut h = Harness::new(vec![]).await;
    h.app.verbose = true; // the loader is verbose-only chrome; this test is about it
    h.type_str("draft");
    // A panel between the loader and the input, so "top-most" is a real claim.
    *h.app.todos.lock().unwrap() = vec![hrdr_agent::Todo {
        content: "ship it".to_string(),
        id: 0,
        status: "in_progress".to_string(),
        evidence: None,
        waits_on: None,
    }];
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    // The loader tracks the *model* working, not merely a turn being in flight.
    h.app.resume_inference_for_test();

    let mut term = Terminal::new(TestBackend::new(56, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);
    let row = |y: u16| -> String {
        (0..56)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let cell = |y: u16| buf.cell(Position::new(2, y)).unwrap().clone();
    let find = |needle: &str| {
        (0..24)
            .find(|&y| row(y).contains(needle))
            .unwrap_or_else(|| panic!("no {needle} row:\n{screen}"))
    };

    let loader_y = find("inferring");
    // It heads the panels: above the todo list, and above the input pane.
    assert!(loader_y < find("ship it"), "above the todos:\n{screen}");
    assert!(loader_y < find("draft"), "above the input:\n{screen}");

    // A blank, untinted row above it (the panel before it ends with its own
    // tinted pad, so this one is the spacer), and the loader row itself is
    // untinted — it is a status line, not a block.
    assert_eq!(
        without_bar(&row(loader_y - 1).chars().take(55).collect::<String>()),
        "",
        "blank row above the loader:\n{screen}"
    );
    assert_eq!(
        cell(loader_y - 1).bg,
        Color::Reset,
        "untinted spacer:\n{screen}"
    );
    assert_eq!(
        cell(loader_y).bg,
        Color::Reset,
        "untinted loader:\n{screen}"
    );

    // Scrolling up takes it away with the rest of the scrollback — that is the
    // point of moving it in: nothing outside the transcript owns a row.
    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let scrolled = buffer_to_string(term.backend().buffer());
    assert!(
        !scrolled.contains("inferring"),
        "the loader scrolls with the transcript:\n{scrolled}"
    );
}

/// The loader — the "inferring"/"generating" line — is verbose-only chrome:
/// normal mode hides it (the status bar carries the turn state), `/verbose on`
/// brings it back.
#[tokio::test]
async fn the_loader_shows_only_in_verbose_mode() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.app.resume_inference_for_test();
    assert!(!h.app.verbose, "normal mode is the default");
    assert!(
        !h.render().contains("inferring"),
        "the loader is hidden in normal mode"
    );

    h.app.verbose = true;
    assert!(
        h.render().contains("inferring"),
        "/verbose on brings the loader back"
    );
}

/// The user's own surfaces — the prompt block and the input pane — wear a bar
/// down their left edge, running their whole height. A tool call shares the
/// prompt's background but not its bar; it isn't the user speaking.
#[tokio::test]
async fn the_prompt_and_input_wear_a_left_bar() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("prompt here"));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"echo hi"}"#.into(),
        result: "hi".into(),
        ok: true,
        done: true,
    }));
    // The lone tool call collapses behind its summary; fan it out so its box —
    // the surface the bar assertions check — renders.
    h.app.verbose = true;
    h.type_str("typing");

    let mut term = Terminal::new(TestBackend::new(54, 26)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);
    let cell = |y: u16| buf.cell(Position::new(0, y)).unwrap();
    let row = |y: u16| -> String {
        (0..54)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let row_of = |needle: &str| (0..26).find(|&y| row(y).contains(needle)).unwrap();

    // The prompt block: the bar spans its padding rows too.
    let prompt_y = row_of("prompt here");
    for y in prompt_y - 1..=prompt_y + 1 {
        assert_eq!(cell(y).symbol(), "┃", "bar on row {y}:\n{screen}");
        assert_eq!(cell(y).fg, h.app.theme.prompt_border);
        assert_eq!(cell(y).bg, h.app.theme.user_bg);
    }

    // The tool block shares the background but wears no bar.
    let tool_y = row_of("✓ shell");
    assert_eq!(
        cell(tool_y).symbol(),
        " ",
        "no bar on a tool block:\n{screen}"
    );
    assert_eq!(
        buf.cell(Position::new(2, tool_y)).unwrap().bg,
        h.app.theme.user_bg
    );

    // The input pane: bar down its whole height, padding rows included.
    let input_y = row_of("typing");
    for y in input_y - 1..=input_y + 1 {
        assert_eq!(cell(y).symbol(), "┃", "bar on input row {y}:\n{screen}");
        assert_eq!(cell(y).fg, h.app.theme.prompt_border);
    }
}

/// The status bar renders through the block renderer: two columns of padding
/// either side, and a blank row above and below it.
#[tokio::test]
async fn the_status_bar_is_a_padded_block() {
    let mut h = Harness::native().await;
    // One row, so the gauge label this test keys off can't be split across a
    // wrap. Where the bar wraps depends on the section widths, which vary with
    // the platform's temp paths — the padding under test does not.
    h.app.statusbar_mode = hrdr_app::StatusBarMode::Truncate;
    let mut term = Terminal::new(TestBackend::new(54, 26)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);
    let row = |y: u16| -> String {
        (0..54)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let status_y = (0..26)
        .find(|&y| row(y).contains("of 1.0k"))
        .expect("the status bar renders");

    assert!(
        row(status_y).starts_with("  "),
        "two columns of padding:\n{screen}"
    );
    // The content is laid out at the inner width, so the last two columns are
    // always padding.
    for x in [52u16, 53] {
        assert_eq!(
            buf.cell(Position::new(x, status_y)).unwrap().symbol(),
            " ",
            "column {x} is padding:\n{screen}"
        );
    }
    assert_eq!(row(status_y - 1).trim(), "", "blank row above:\n{screen}");
    // Its own trailing pad row is the last row on the screen — the status bar is
    // the bottom-most chrome now that the footer is gone.
    assert_eq!(row(status_y + 1).trim(), "", "blank row below:\n{screen}");
    assert_eq!(
        status_y + 1,
        25,
        "the status bar sits at the bottom:\n{screen}"
    );
}

/// There is no footer: the row that used to carry the editor's mode, the draft
/// size and the keybindings is gone entirely. The keys live in `/help`, and the
/// mode is signalled by the cursor's shape (see `tui::sync_cursor`).
#[tokio::test]
async fn the_footer_is_gone_and_the_keys_live_in_help() {
    let mut h = Harness::new(vec![]).await;
    h.type_str("draft");

    let mut term = Terminal::new(TestBackend::new(70, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        !screen.contains("[TEXT]"),
        "the mode left the screen:\n{screen}"
    );
    assert!(
        !screen.contains("~2 tok · 5 ch"),
        "the draft size left the screen:\n{screen}"
    );
    assert!(
        !screen.contains("Enter=send"),
        "the keybindings left the screen:\n{screen}"
    );

    // `/help` lists them, including the plain engine's own hint. (A fresh
    // harness: the draft above would otherwise prefix the command.)
    let mut h = Harness::new(vec![]).await;
    h.type_str("/help");
    h.press(KeyCode::Enter);
    // `/help` is a data command: its output lives in the Esc-dismissible popup.
    let help = h
        .app
        .popup
        .as_ref()
        .map(|p| p.text.clone())
        .expect("/help popup");
    assert!(help.contains("Keys:"), "the engine's keys:\n{help}");
    assert!(help.contains("Enter=send"), "the engine's keys:\n{help}");
    assert!(help.contains("Ctrl+G=$EDITOR"), "{help}");
    assert!(help.contains("@path attaches a file"), "{help}");
    assert!(help.contains("click a tool block"), "{help}");
}

/// The "follow output" and quit-confirm banners share one render path: same row
/// above the input pane, same bold centering — only their text and colors
/// differ. The quit confirmation takes the row when both would apply.
#[tokio::test]
async fn both_banners_render_through_the_same_path() {
    let mut h = Harness::new(vec![]).await;
    for i in 0..30 {
        h.app.push_entry(Entry::system(format!("filler {i}")));
    }

    let mut term = Terminal::new(TestBackend::new(50, 20)).unwrap();
    let cell = |term: &Terminal<TestBackend>, x: u16, y: u16| {
        let c = term.backend().buffer().cell(Position::new(x, y)).unwrap();
        (c.fg, c.bg, c.modifier)
    };
    let label = |term: &Terminal<TestBackend>, rect: crate::app::HitRect| -> String {
        let buf = term.backend().buffer();
        (rect.x..rect.x + rect.w)
            .filter_map(|x| {
                buf.cell(Position::new(x, rect.y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };

    // Scrolled up: the END banner, in the warn colors.
    h.app.scroll_offset = 5;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let follow = h.app.end_button.expect("the END banner is drawn");
    assert!(label(&term, follow).contains("Press END"));
    let (fg, bg, m) = cell(&term, follow.x + 1, follow.y);
    assert_eq!((fg, bg), (Color::Black, h.app.theme.warn));
    assert!(m.contains(ratatui::style::Modifier::BOLD), "bold");

    // Arming the quit takes the same row, in the error colors, flanked by its
    // icon, and is not clickable.
    h.app.quit_armed = true;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        h.app.end_button.is_none(),
        "the quit banner isn't clickable"
    );
    let screen = buffer_to_string(term.backend().buffer());
    let quit_row: String = (0..50)
        .filter_map(|x| {
            term.backend()
                .buffer()
                .cell(Position::new(x, follow.y))
                .map(|c| c.symbol().to_string())
        })
        .collect();
    let at = quit_row
        .find("Press Ctrl+C again to quit")
        .unwrap_or_else(|| panic!("the quit banner takes the follow banner's row:\n{screen}"));
    // The icon flanks the label on both sides.
    assert!(
        quit_row.contains("● Press Ctrl+C again to quit ●"),
        "the icon flanks the label: {quit_row:?}"
    );
    // Sample the quit banner's own cells — it is a different width, so it is
    // centered on different columns.
    let (fg, bg, m) = cell(&term, at as u16, follow.y);
    assert_eq!((fg, bg), (Color::White, h.app.theme.error));
    assert!(m.contains(ratatui::style::Modifier::BOLD), "bold");
}

// ---------------------------------------------------------------------------
// Autosave on quit/cancel mid-turn
// ---------------------------------------------------------------------------

/// Pump the turn channel until a streamed chunk of assistant text has landed
/// in the transcript, then stop — proof that the agent already pushed the
/// user message into its own history (that happens synchronously, before any
/// network I/O) and that a partial reply is now visible, without waiting for
/// the turn to actually finish.
async fn pump_until_partial_reply(h: &mut Harness) {
    loop {
        let msg = h.rx.recv().await.expect("the mock server always replies");
        h.app.on_turn_msg(msg);
        if h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Assistant(t) if t.contains("partial")))
        {
            return;
        }
    }
}

/// Cancelling a running turn (Ctrl+C, Esc) autosaves immediately: the user's
/// message and whatever partial reply had streamed in before the cancel must
/// reach disk, since no `Done` will ever arrive to trigger the usual
/// end-of-turn autosave.
///
/// Regression: `cancel_turn` cleared the turn state and dropped the queue but
/// never called `autosave` — a turn cancelled mid-stream vanished from the
/// session file entirely.
#[tokio::test]
async fn cancelling_a_turn_autosaves_the_in_progress_transcript() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::MultiChunk(vec![
        "partial ".into(),
        "reply".into(),
    ])])
    .await;

    h.type_str("investigate the bug");
    h.press(KeyCode::Enter);
    assert!(h.app.running(), "the turn is in flight");
    pump_until_partial_reply(&mut h).await;

    h.app.cancel_turn();
    assert!(!h.app.running(), "cancelled");
    // `cancel_turn`'s save is best-effort (it `try_lock`s and skips while the
    // just-aborted turn task still holds the agent lock). Await the reap to
    // release it, then save — the deterministic equivalent of the catch-up save
    // a later checkpoint performs.
    h.app.reap_cancelled_turn().await;
    h.app.autosave();
    // The save is written off-thread; wait for its SaveDone before reading
    // the file.
    h.save_drain().await;

    let id = h
        .app
        .state()
        .id
        .clone()
        .expect("cancel_turn autosaved and assigned a session id");
    let loaded =
        hrdr_app::Session::load(&h.app.current_cwd(), &id, true).expect("session file written");
    assert!(
        loaded
            .state
            .transcript
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t == "investigate the bug")),
        "the user's message survives the cancel"
    );
    assert!(
        loaded
            .state
            .transcript
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Assistant(t) if t.contains("partial"))),
        "the partial reply survives the cancel"
    );
}

/// Quitting mid-turn (Ctrl+Q, double Ctrl+C, `/exit`)
/// must not lose the in-progress transcript either: `App::request_quit`
/// cancels the running turn first (which autosaves) before arming
/// `should_quit`.
///
/// Regression: every quit path set `should_quit` directly, so the running
/// turn's background task — and the visible message + partial reply it
/// carried — was simply abandoned, and nothing ever autosaved it.
#[tokio::test]
async fn quitting_mid_turn_autosaves_the_in_progress_transcript() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::MultiChunk(vec![
        "partial ".into(),
        "reply".into(),
    ])])
    .await;

    h.type_str("investigate the bug");
    h.press(KeyCode::Enter);
    pump_until_partial_reply(&mut h).await;

    // Ctrl+Q: an immediate, deliberate quit while a turn is running.
    h.app
        .on_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL));
    assert!(h.app.should_quit, "Ctrl+Q arms the quit");
    assert!(!h.app.running(), "the in-flight turn was cancelled first");

    // Finish the quit exactly as the run loop does on `should_quit`: reap the
    // cancelled turn (which releases the agent lock), then the graceful-exit
    // save, which writes the clean-shutdown marker to disk.
    h.app.reap_cancelled_turn().await;
    h.app
        .save_on_graceful_exit()
        .await
        .expect("graceful exit save should succeed");

    let id = h
        .app
        .state()
        .id
        .clone()
        .expect("quitting mid-turn autosaved and assigned a session id");
    let loaded =
        hrdr_app::Session::load(&h.app.current_cwd(), &id, true).expect("session file written");
    assert!(
        loaded
            .state
            .transcript
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t == "investigate the bug")),
        "the user's message survives the quit"
    );
    assert!(
        loaded
            .state
            .transcript
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Assistant(t) if t.contains("partial"))),
        "the partial reply survives the quit"
    );
}

/// The scrollback cap evicts the oldest *conversation* entries but must never
/// touch the intro block (`Entry::header()` + the welcome/config `Notice`s
/// pushed in `App::new`) — that banner should survive no matter how long the
/// session runs.
///
/// Regression: `prune_scrollback` counted leading `EntryKind::System`
/// entries as the protected head, but the intro is `Header` + `Notice`, so
/// `head` was always 0 and the welcome banner was the very first thing
/// evicted once the transcript grew past the cap.
#[tokio::test]
async fn pruning_keeps_the_header_banner_not_a_leading_system_entry() {
    let mut h = Harness::new(vec![]).await;
    h.app.scrollback = 5;
    assert!(
        matches!(h.app.transcript()[0].kind, EntryKind::Header),
        "the header opens every session"
    );

    for i in 0..20 {
        h.app.push_entry(Entry::system(format!("entry {i}")));
    }

    assert!(
        matches!(h.app.transcript()[0].kind, EntryKind::Header),
        "the header banner must survive pruning: {:?}",
        h.app.transcript()[0].kind
    );
    assert!(
        h.app.transcript().len() <= 5,
        "the scrollback cap is enforced"
    );
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::System(s) if s == "entry 0")),
        "the oldest conversation entry was evicted"
    );
    assert!(
        h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::System(s) if s == "entry 19")),
        "the newest conversation entry is kept"
    );
}

/// In vim, Esc and Enter go to a half-finished editor state before the app:
/// during a turn Esc leaves Visual instead of arming the cancel, and Enter
/// finishes a `/search` instead of sending the draft.
#[tokio::test]
async fn vim_esc_and_enter_finish_the_editor_state_first() {
    let mut h = Harness::new(vec![]).await;
    h.app.editor = Box::new(hrdr_editor::VimEngine::new());
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    for c in "ifoo bar".chars() {
        h.app.on_key(key(c));
    }
    h.press(KeyCode::Esc);
    assert!(
        !h.app.cancel_armed,
        "leaving Insert does not arm the cancel"
    );

    h.app.on_key(key('v'));
    h.press(KeyCode::Esc);
    assert!(!h.app.cancel_armed, "leaving Visual does not arm it either");
    assert_eq!(h.app.editor.mode_label(), "NORMAL");

    for c in "0/ba".chars() {
        h.app.on_key(key(c));
    }
    h.press(KeyCode::Enter);
    assert_eq!(h.app.steering_len_for_test(), 0, "Enter ended the search");
    assert_eq!(h.app.editor.content().trim_end(), "foo bar");

    h.press(KeyCode::Esc);
    assert!(
        h.app.cancel_armed,
        "an idle Normal-mode Esc arms the cancel"
    );
    h.press(KeyCode::Enter);
    assert_eq!(h.app.steering_len_for_test(), 1, "an idle Enter sends");
}

/// Ctrl+D after a pending `d` is the operator's motion, not a transcript
/// scroll; once the operator is dropped, Ctrl+D scrolls again.
#[tokio::test]
async fn vim_ctrl_d_after_an_operator_does_not_scroll() {
    let mut h = Harness::new(vec![]).await;
    h.app.editor = Box::new(hrdr_editor::VimEngine::new());
    h.app.transcript_height = 20;
    h.app.scroll_offset = 10;
    let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
    h.app
        .on_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
    h.app.on_key(ctrl_d);
    assert_eq!(h.app.scroll_offset, 10, "Ctrl+D went to the operator");
    h.press(KeyCode::Esc);
    h.app.on_key(ctrl_d);
    assert!(h.app.scroll_offset < 10, "an idle Ctrl+D scrolls");
}

/// A plain engine whose every key runs into a clipboard failure — a stand-in
/// for a vim yank on a machine without a clipboard, which a test cannot cause.
struct FailingClipboardEngine(hrdr_editor::PlainEngine);

impl hrdr_editor::EditorEngine for FailingClipboardEngine {
    fn feed_key(&mut self, key: hrdr_editor::EditorKey) {
        self.0.feed_key(key);
    }
    fn content(&self) -> String {
        self.0.content()
    }
    fn set_content(&mut self, text: &str) {
        self.0.set_content(text);
    }
    fn mode_label(&self) -> &'static str {
        self.0.mode_label()
    }
    fn is_insert(&self) -> bool {
        self.0.is_insert()
    }
    fn wants_submit(&self, key: &hrdr_editor::EditorKey) -> bool {
        self.0.wants_submit(key)
    }
    fn keybind_hint(&self) -> &'static str {
        self.0.keybind_hint()
    }
    fn take_notice(&mut self) -> Option<&'static str> {
        Some("clipboard unavailable")
    }
}

impl hrdr_editor::TuiRender for FailingClipboardEngine {
    fn render(&mut self, frame: &mut ratatui::Frame, area: ratatui::layout::Rect) {
        self.0.render(frame, area);
    }
}

/// What a key ran into in the editor reaches the user as a toast.
#[tokio::test]
async fn an_editor_notice_after_a_key_becomes_a_toast() {
    let mut h = Harness::new(vec![]).await;
    h.app.editor = Box::new(FailingClipboardEngine(hrdr_editor::PlainEngine::new()));
    h.app
        .on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    assert_eq!(h.app.toasts.last_body(), Some("clipboard unavailable"));
}

/// Vim undo reaches across a history recall: the recalled text replaced the
/// draft as one undoable edit, so `u` brings the draft back instead of finding
/// an emptied undo history.
#[tokio::test]
async fn vim_undo_brings_back_the_draft_a_recall_replaced() {
    let mut h = Harness::new(vec![]).await;
    h.app.editor = Box::new(hrdr_editor::VimEngine::new());
    h.app.record_history("sent earlier");
    let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    for c in "idraft".chars() {
        h.app.on_key(key(c));
    }
    h.app
        .on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    h.app.on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(h.app.editor.content().trim_end(), "sent earlier");
    h.app.on_key(key('u'));
    assert_eq!(h.app.editor.content().trim_end(), "draft");
}

/// Ctrl+D scrolls and never quits, whatever the box holds.
///
/// It used to end the session on an empty input, shell-style, from an arm that
/// sat above the Normal-mode scroll so it won in every mode. That is gone: a key
/// that scrolls or quits depending on whether the box happens to be empty ends
/// sessions by accident, and its pair Ctrl+U never quit anything. Quitting is
/// Ctrl+Q, Ctrl+C twice, or `/exit`.
///
/// Empty *and* non-empty are both asserted, because the old behaviour differed
/// between them — a test that only tried one would still pass with the quit arm
/// back in place.
#[tokio::test]
async fn ctrl_d_scrolls_and_never_quits() {
    let mut h = Harness::new(vec![]).await;
    h.app.editor = Box::new(hrdr_editor::VimEngine::new());
    assert_eq!(
        h.app.editor.mode_label(),
        "NORMAL",
        "vim starts in Normal mode"
    );
    h.app.transcript_height = 20;

    // A non-empty draft scrolls down — the offset is measured from the bottom,
    // so scrolling down *decreases* it. Start scrolled up to see the move.
    h.app.editor.set_content("a draft in progress");
    h.app.scroll_offset = 10;
    h.app
        .on_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    assert!(!h.app.should_quit, "a non-empty draft must not quit");
    assert!(h.app.scroll_offset < 10, "Normal-mode Ctrl+D scrolls");

    // The case that used to quit: an empty box scrolls exactly the same way.
    h.app.editor.set_content("");
    h.app.scroll_offset = 10;
    h.app
        .on_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    assert!(!h.app.should_quit, "an empty box must not quit either");
    assert!(
        h.app.scroll_offset < 10,
        "an empty box scrolls rather than quitting"
    );

    // And a box holding only a pasted image — the state that made the old
    // text-only emptiness test disagree with every other key — is no different,
    // because nothing about Ctrl+D asks what the composer holds any more.
    let m = mock_clipboard(hjkl_clipboard::Capabilities::all());
    m.preset_available(
        hjkl_clipboard::Selection::Clipboard,
        Ok(vec![hjkl_clipboard::MimeType::Png]),
    );
    m.preset_get(
        hjkl_clipboard::Selection::Clipboard,
        hjkl_clipboard::MimeType::Png,
        Ok(png_bytes(64)),
    );
    h.app.clipboard = Some(hjkl_clipboard::Clipboard::with_backend(Box::new(m)));
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1, "the paste landed");
    h.app.scroll_offset = 10;
    h.app
        .on_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    assert!(!h.app.should_quit, "a pending image must not quit either");
    assert_eq!(
        h.app.pending_attachments.len(),
        1,
        "and the image is still on the composer"
    );
}

/// A mistyped slash command (`/exprot`) is caught and reported instead of
/// silently becoming a full model turn — it's shaped like an attempted
/// command (a single leading `/word` token, letters/digits/hyphens only),
/// just not a registered one.
///
/// Regression: `handle_slash` returning `false` for an unrecognized command
/// fell straight through to `send_main`, so a typo silently became a chat
/// message sent to the model.
#[tokio::test]
async fn an_unrecognized_slash_command_is_reported_not_sent_to_the_model() {
    let mut h = Harness::new(vec![]).await;

    h.type_str("/exprot");
    h.press(KeyCode::Enter);

    assert!(!h.app.running(), "no turn should have been spawned");
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(_))),
        "the typo must not enter the conversation as a user message"
    );
    let screen = h.render();
    assert!(
        screen.contains("unknown command"),
        "should report the typo:\n{screen}"
    );
}

/// A message that merely starts with `/` but isn't command-shaped (a real
/// path, with a further `/` in it) still goes to the model as usual — the
/// unknown-command guard must not swallow legitimate messages.
#[tokio::test]
async fn a_path_like_message_starting_with_slash_still_sends() {
    let mut h = Harness::new(vec![MockReply::Text("looks fine to me".into())]).await;
    h.submit("/etc/hosts looks wrong, can you check?").await;

    assert!(
        h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t.starts_with("/etc/hosts"))),
        "a path-shaped message should be sent as a normal chat message"
    );
}

/// The `/login` modal drives the whole flow: a provider picker first (same
/// chrome as the other pickers), then a masked key field for a key-based
/// provider. The raw key never renders and never touches the input editor,
/// and Esc cancels without saving.
#[tokio::test]
async fn login_modal_flow_masks_the_key_entry() {
    let mut h = Harness::new(vec![]).await;
    h.submit("/login").await;
    assert!(
        matches!(
            h.app.login_modal,
            Some(crate::app::LoginModal::Providers(_))
        ),
        "/login opens the provider picker"
    );
    let screen = h.render();
    assert!(screen.contains("OpenAI"), "providers listed:\n{screen}");
    assert!(screen.contains("OAuth"), "auth-method column:\n{screen}");

    // Narrow to OpenAI (remote, key-based) and continue → the key phase.
    h.type_str("openai");
    h.press(KeyCode::Enter);
    assert!(
        matches!(h.app.login_modal, Some(crate::app::LoginModal::Key { .. })),
        "a key-based provider advances to the key field"
    );
    let screen = h.render();
    assert!(
        screen.contains("PLAINTEXT"),
        "the storage warning shows:\n{screen}"
    );

    h.type_str("sk-super-secret-value");
    let screen = h.render();
    assert!(
        !screen.contains("sk-super-secret"),
        "the raw key must never render:\n{screen}"
    );
    assert!(
        screen.contains('•'),
        "masked bullets render in its place:\n{screen}"
    );
    assert!(
        h.app.editor.content().is_empty(),
        "the key bypasses the input editor entirely"
    );

    // Esc cancels without saving anything.
    h.press(KeyCode::Esc);
    assert!(h.app.login_modal.is_none(), "Esc closes the modal");
}

/// A browser login's late result is applied only when its `login_id` matches the
/// current `Authorizing` pending state — a stale/duplicate login is ignored.
#[tokio::test]
async fn browser_login_ignores_a_stale_login_id() {
    let mut h = Harness::new(vec![]).await;
    h.app.login_modal = Some(crate::app::LoginModal::Authorizing {
        login_id: 2,
        provider: "openai".to_string(),
        label: "ChatGPT".to_string(),
    });
    // A late result from an older login (id 1) must not disturb id 2.
    h.app.on_browser_login(hrdr_app::BrowserLoginOutcome {
        login_id: 1,
        provider: "openai".to_string(),
        token_saved: true,
        error: None,
    });
    assert!(
        matches!(
            h.app.login_modal,
            Some(crate::app::LoginModal::Authorizing { login_id: 2, .. })
        ),
        "a stale login result must leave the current pending login intact"
    );
}

/// Esc abandons an in-flight browser login; a later result for it is then
/// dropped (no matching `Authorizing`).
#[tokio::test]
async fn browser_login_esc_cancels_then_late_result_is_dropped() {
    let mut h = Harness::new(vec![]).await;
    h.app.login_modal = Some(crate::app::LoginModal::Authorizing {
        login_id: 1,
        provider: "openai".to_string(),
        label: "ChatGPT".to_string(),
    });
    // A long-lived task stands in for the real callback/exchange future.
    let handle = tokio::spawn(async {
        std::future::pending::<()>().await;
    });
    h.app.browser_login_task = Some(handle);
    h.press(KeyCode::Esc);
    assert!(
        h.app.login_modal.is_none(),
        "Esc abandons the pending login"
    );
    assert!(
        h.app.browser_login_task.is_none(),
        "Esc aborts + drops the in-flight login task (freeing the callback port)"
    );
    // The in-flight task's late result now matches nothing → no-op.
    h.app.on_browser_login(hrdr_app::BrowserLoginOutcome {
        login_id: 1,
        provider: "openai".to_string(),
        token_saved: true,
        error: None,
    });
    assert!(
        h.app.login_modal.is_none(),
        "a cancelled login's late result does nothing"
    );
}

/// A matching, successful ChatGPT browser login runs the switch transaction: the
/// modal closes, a usable default model is seeded, and the model picker opens so
/// the user can switch to another entitled model.
///
/// The login targets the merged built-in `openai` (the OAuth credential lives in
/// the `openai` slot), which declares no default model — so the login slice seeds
/// the ChatGPT subscription default (`gpt-5.5`) as the model last used on `openai`.
/// The switch then lands on a talkable model instead of stalling on `NeedsModel`,
/// and the picker still opens for a deliberate choice.
#[tokio::test]
async fn browser_login_success_seeds_default_and_opens_the_model_picker() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.login_modal = Some(crate::app::LoginModal::Authorizing {
        login_id: 7,
        provider: "openai".to_string(),
        label: "ChatGPT subscription".to_string(),
    });
    h.app.on_browser_login(hrdr_app::BrowserLoginOutcome {
        login_id: 7,
        provider: "openai".to_string(),
        token_saved: true,
        error: None,
    });
    assert!(
        h.app.login_modal.is_none(),
        "the switch transaction closed the modal"
    );
    assert!(
        h.app.model_selector.is_some(),
        "the post-login model picker opens to choose an entitled model"
    );
    // The subscription default was seeded as the model last used on `openai`, so
    // the session lands on a talkable model even without a picker choice.
    let seeded = hrdr_agent::model_for_provider(
        &hrdr_agent::ProviderName::new("openai"),
        &hrdr_agent::AgentConfig::default(),
    )
    .expect("a default model is recorded for openai after ChatGPT login");
    assert_eq!(seeded.model(), hrdr_agent::CHATGPT_DEFAULT_MODEL);
}

/// A failed (matching) browser login reports the error and closes the modal
/// without switching.
#[tokio::test]
async fn browser_login_failure_reports_and_closes() {
    let mut h = Harness::new(vec![]).await;
    h.app.login_modal = Some(crate::app::LoginModal::Authorizing {
        login_id: 3,
        provider: "openai".to_string(),
        label: "ChatGPT".to_string(),
    });
    h.app.on_browser_login(hrdr_app::BrowserLoginOutcome {
        login_id: 3,
        provider: "openai".to_string(),
        token_saved: false,
        error: Some("authorization was rejected".to_string()),
    });
    assert!(
        h.app.login_modal.is_none(),
        "a failed login closes the modal"
    );
    assert!(
        h.app
            .toasts
            .last_body()
            .is_some_and(|t| t.contains("login failed")),
        "the failure is reported to the user"
    );
}

/// A catalog load from a superseded generation (picker closed/reopened or
/// provider changed since it began) must not touch the current picker.
#[tokio::test]
async fn model_catalog_stale_generation_is_dropped() {
    let mut h = Harness::new(vec![]).await;
    h.app.model_gen = 5;
    h.app.model_selector = Some(crate::app::model_selector(vec![]));
    h.app.model_loading = true;
    h.app.apply_catalog_result(
        4, // an older generation
        vec![hrdr_agent::ChatGptModel {
            slug: "gpt-5.5".to_string(),
            label: "GPT-5.5".to_string(),
            context_window: Some(400_000),
            ..Default::default()
        }],
        hrdr_agent::CatalogSource::Fresh,
        None,
    );
    assert!(
        h.app.model_loading,
        "a stale result leaves loading untouched"
    );
    assert!(
        h.app.model_source.is_none(),
        "a stale result sets no source"
    );
}

/// A matching-generation catalog load merges the entitled rows into the open
/// picker and records the source.
#[tokio::test]
async fn model_catalog_matching_generation_merges_rows() {
    let mut h = Harness::new(vec![]).await;
    h.app.model_gen = 7;
    h.app.model_selector = Some(crate::app::model_selector(vec![]));
    h.app.model_loading = true;
    h.app.apply_catalog_result(
        7,
        vec![hrdr_agent::ChatGptModel {
            slug: "gpt-5.5".to_string(),
            label: "GPT-5.5".to_string(),
            context_window: Some(400_000),
            ..Default::default()
        }],
        hrdr_agent::CatalogSource::Fresh,
        None,
    );
    assert!(!h.app.model_loading, "loading cleared on a matching result");
    assert_eq!(h.app.model_source, Some(hrdr_agent::CatalogSource::Fresh));
    let sel = h.app.model_selector.as_ref().unwrap();
    assert!(
        sel.rows()
            .any(|c| c.provider == "openai" && c.model == "gpt-5.5"),
        "the entitled ChatGPT row is merged into the picker, under the CANONICAL \
         provider name every other row carries"
    );
}

/// Whether a `!command` test must skip for want of a shell — locally only; on CI
/// a missing shell fails it.
fn no_user_shell() -> bool {
    hrdr_test_support::skip_for_want_of(
        "a shell (bash or sh)",
        hrdr_tools::Shell::detect().is_some(),
    )
}

/// Poll the shared background registry until `pred` holds for entry `id`.
///
/// A detached command's supervisor is a spawned task, so its entry flips to done
/// on its own schedule — the test waits for the state it is about rather than
/// sleeping a fixed time.
async fn wait_for_background_entry(
    h: &Harness,
    id: u64,
    what: &str,
    pred: impl Fn(&hrdr_tools::BackgroundTask) -> bool,
) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let hit = h
            .app
            .background_tasks
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.id == id)
            .is_some_and(&pred);
        if hit {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// A `!command` runs detached — exactly the run `shell` with `background: true`
/// gets. It returns at once (the composer takes the next prompt), registers a
/// background panel row and the status count, and its output reaches the model
/// as one normal background delivery when it finishes. It is not a tool call:
/// no transcript tool block opens.
#[tokio::test]
async fn bang_command_runs_in_the_background_and_delivers_its_result_once() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    // A native status bar so the running count is part of the render, and a
    // reply per turn: the second prompt's turn, then the wake-up turn that
    // delivers the command's result.
    let mut h = Harness::build_with_ui(
        vec![
            MockReply::Text("first".to_string()),
            MockReply::Text("second".to_string()),
            MockReply::Text("third".to_string()),
        ],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| ui.statusbar_renderer = Some("native".to_string()),
    )
    .await;

    h.type_str("!sleep 1; echo user-bg");
    h.press(KeyCode::Enter);
    assert!(!h.app.running(), "no model turn spawns for a !command");
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Tool { .. })),
        "a !command is not a tool call and opens no transcript block: {:?}",
        h.app
            .transcript()
            .iter()
            .map(|e| &e.kind)
            .collect::<Vec<_>>()
    );

    let (id, label) = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .map(|t| (t.id, t.label.clone()))
        .expect("the command registered a BackgroundKind::Command entry");
    assert_eq!(
        label, "shell: sleep 1; echo user-bg",
        "the label is the same `<type>: <preview>` a detached `shell` writes"
    );
    assert_eq!(
        h.app.running_background_commands(),
        1,
        "the status bar counts it as a running command"
    );
    let screen = h.render_h(50);
    assert!(
        screen.contains(&format!("#{id} {label}")),
        "the command has a background panel row:\n{screen}"
    );
    assert!(
        screen.contains(" bg 1 "),
        "the status bar shows the running count:\n{screen}"
    );

    // The composer came back at once: a second prompt is typed and sent while
    // the command is still running, and it opens its own turn immediately.
    h.type_str("second prompt");
    assert_eq!(
        h.app.editor.content(),
        "second prompt",
        "the composer takes input while the command runs"
    );
    h.press(KeyCode::Enter);
    assert!(
        h.app.running(),
        "the second prompt started its own turn at once"
    );
    h.pump().await;

    // The command finishes on its own; whatever that turn delivered, the idle
    // wake delivers the rest.
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
    h.app.maybe_deliver_background();
    h.pump().await;

    // The result is a normal background delivery, and it lands exactly once.
    let delivery_prefix = format!("[Background task #{id} (");
    let messages = h.app.agent.try_lock().expect("idle").messages_owned();
    let deliveries: Vec<&str> = messages
        .iter()
        .filter_map(|m| m.content.as_deref())
        .filter(|c| c.contains(&delivery_prefix))
        .collect();
    assert_eq!(
        deliveries.len(),
        1,
        "the completion is delivered to the agent exactly once: {deliveries:?}"
    );
    assert!(
        deliveries[0].contains(&label) && deliveries[0].contains("user-bg"),
        "the delivery names the command and carries its output: {}",
        deliveries[0]
    );

    let (result, finished_at, delivered) = {
        let tasks = h.app.background_tasks.lock().unwrap();
        let t = tasks
            .iter()
            .find(|t| t.id == id)
            .expect("a finished command is retained for /background");
        (t.result.clone(), t.finished_at, t.delivered)
    };
    assert!(
        result.as_deref().is_some_and(|r| r.contains("user-bg")),
        "the entry carries the command's output: {result:?}"
    );
    assert!(
        finished_at.is_some(),
        "the completion stamped the entry's finish time"
    );
    assert!(delivered, "the entry is marked delivered");

    // The delivery is part of the conversation, so it is in the saved session:
    // a resume sees that the command ran and what it printed.
    h.save_drain().await;
    let id = h
        .app
        .state()
        .id
        .clone()
        .expect("the delivery turn autosaved a session");
    let loaded =
        hrdr_app::Session::load(&h.app.current_cwd(), &id, true).expect("session file written");
    assert!(
        loaded.state.transcript.iter().any(|e| matches!(
            &e.kind,
            EntryKind::Notice(t) if t.contains("user-bg")
        )) || loaded
            .state
            .messages
            .iter()
            .any(|m| m.content.as_deref().is_some_and(|c| c.contains("user-bg"))),
        "the command's result survives the resume, in the transcript or the history"
    );
}

/// A `!command` printing raw ESC sequences must not reach the terminal as a
/// live escape — the render sanitizer replaces control bytes with a visible
/// cell before they become buffer symbols. A `!command`'s output reaches the
/// screen through the background panel row and its `/background` detail popup,
/// so those are the surfaces that have to defuse it; without the sanitizer,
/// `\x1b[2J` (clear screen) or `\x1b[?25l` (hide cursor) would be written
/// straight through.
#[tokio::test]
async fn a_hostile_shell_outputs_esc_never_reaches_the_terminal_buffer() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    // `printf` is a bash builtin, so no external binary is needed.
    h.type_str(r"!printf 'esc:\x1b[2J\x1b[?25l done'");
    h.press(KeyCode::Enter);

    let id = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .map(|t| t.id)
        .expect("the command registered a background entry");
    // Wait for the output to reach the entry's live log and for the run to end,
    // so the assertions below read a settled log rather than a partial one.
    wait_for_background_entry(&h, id, "the command's output never streamed", |t| {
        t.log.contains("esc:")
    })
    .await;
    wait_for_background_entry(&h, id, "the command never finished", |t| t.done).await;

    // The panel row shows the log's last line while it runs.
    let screen = h.render_h(50);
    assert!(
        !screen.contains('\x1b'),
        "no raw ESC byte reaches the rendered panel: {screen:?}"
    );

    h.submit(&format!("/background {id}")).await;
    let popup = h.app.popup.as_ref().expect("the detail popup opened");
    assert!(
        popup.text.contains("esc:"),
        "the popup shows the command's log: {}",
        popup.text
    );
    let screen = h.render();
    assert!(
        screen.contains("esc:") && screen.contains("done"),
        "the output is on screen: {screen}"
    );
    assert!(
        !screen.contains('\x1b'),
        "no raw ESC byte reaches the rendered buffer: {screen:?}"
    );
    // The escape is defused, not deleted: the CSI body stays readable as text.
    assert!(
        screen.contains("·[2J") || screen.contains("·[?25l"),
        "the ESC is replaced by a visible cell: {screen:?}"
    );
}

/// `:!command` is the `!` shell escape under the ex-style prefix — vim
/// muscle memory types `:!git status` and means the shell, not a command
/// named `!`. It takes the exact `!` path: no model turn spawns, and the
/// command registers the same detached background run.
#[tokio::test]
async fn colon_bang_runs_the_same_user_shell_command() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.type_str(":!echo hello-from-colon-bang");
    h.press(KeyCode::Enter);
    assert!(!h.app.running(), "no model turn spawns for a :!command");

    let (id, label) = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .map(|t| (t.id, t.label.clone()))
        .expect("the :!command registered a background entry");
    assert_eq!(label, "shell: echo hello-from-colon-bang", "{label}");
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Tool { .. })),
        "no transcript tool block opens"
    );

    wait_for_background_entry(&h, id, "the :!command never finished", |t| t.done).await;
    let result = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.id == id)
        .and_then(|t| t.result.clone())
        .expect("the entry carries its result");
    assert!(
        result.contains("hello-from-colon-bang"),
        "the command's output is the entry's result: {result}"
    );
}

/// A second `!command` typed while one is already running is refused before
/// anything is registered: no panel row, no delivery owed, no transcript
/// artifact — the slot frees when the first one finishes.
#[tokio::test]
async fn a_second_bang_command_while_one_runs_leaves_no_phantom_block() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    // A command that stays alive long enough for a second submission.
    h.type_str("!sleep 2");
    h.press(KeyCode::Enter);
    let first = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .map(|t| t.id)
        .expect("the first !command registered an entry");
    // The second !command is refused, with no registry artifact.
    h.type_str("!echo hi");
    h.press(KeyCode::Enter);
    let commands = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .filter(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .count();
    assert_eq!(
        commands, 1,
        "the rejected command must not register a second entry"
    );
    assert!(
        h.app
            .toasts
            .last_body()
            .is_some_and(|t| t.contains("already running")),
        "the refusal message is shown"
    );
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Tool { .. })),
        "neither command opened a transcript tool block"
    );

    // Once the first finishes, the slot frees and a new command is accepted.
    wait_for_background_entry(&h, first, "the first !command never finished", |t| t.done).await;
    h.type_str("!echo after");
    h.press(KeyCode::Enter);
    let accepted = h.app.background_tasks.lock().unwrap().iter().any(|t| {
        t.kind == hrdr_tools::BackgroundKind::Command
            && t.id != first
            && t.label == "shell: echo after"
    });
    assert!(accepted, "a new !command is accepted once the slot is free");
}

/// **`!command` runs as the user, with no OS confinement — and nothing else does.**
///
/// The relief valve the whole design now leans on. With escalation removed this is
/// the only way to run something the sandbox would refuse, so a refactor that
/// routed the bang path through `sandboxed_shell_command` "for consistency" would
/// delete the last way out and no other test would notice.
///
/// Proved as a property of the real backend rather than by inspecting a flag: the
/// session runs in `read` mode, where an *agent's* shell may write nowhere at all,
/// and the probe is a write into the working directory. Unconfined, it lands.
/// Confined — under Landlock or Seatbelt alike, since `read` grants no
/// writable root on any of them — it would die on EROFS. Read mode rather than a
/// path outside the roots on purpose: in `write` mode `env::temp_dir()` is
/// writable, and every path a test can write to lives under it.
///
/// Unix-only: Windows `read` mode confines by re-executing
/// `std::env::current_exe()`, which inside this test binary is the test harness —
/// a regression here would hand libtest the wrapper's argv and wedge the job
/// instead of failing it. `apps/hrdr/tests/sandbox_windows.rs` covers that backend
/// against the real binary.
#[cfg(unix)]
#[tokio::test]
async fn a_bang_command_runs_unsandboxed() {
    let _data_home = isolated_data_home();
    let mut h = Harness::read_only_sandbox().await;
    // The confinement is real for the agent: nothing is writable to it.
    assert!(
        h.app
            .agent
            .try_lock()
            .expect("idle")
            .sandbox_policy()
            .writable_roots
            .is_empty(),
        "read mode must grant the agent no writable root, or this proves nothing"
    );

    let probe = h._tmp.path().join("bang-ran-as-the-user");
    h.type_str(&format!("!touch {}", probe.display()));
    h.press(KeyCode::Enter);

    let id = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .map(|t| t.id)
        .expect("the command registered a background entry");
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;

    assert!(
        probe.exists(),
        "the user's own command must not be confined — it wrote nothing:\n{}",
        h.render()
    );
}

/// A `!command` that dumps far more than the result cap must not grow memory to
/// match: the entry's live log stays inside its ring, the pipes are drained for
/// the whole run (so nothing backs up and deadlocks), and the settled result
/// stays bounded while the complete output sits in the spool.
#[tokio::test]
async fn bang_command_output_is_bounded_and_spooled_exactly() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    // Keep the payload well past both output caps, but use larger records so
    // the test spends its budget draining output rather than rendering events.
    const LINE_BYTES: usize = 1023;
    const RECORDS: usize = 2048;
    let line = "x".repeat(LINE_BYTES);
    let payload = format!("{line}\n").repeat(RECORDS);
    let command = match hrdr_tools::Shell::detect().expect("user shell already checked") {
        hrdr_tools::Shell::Bash | hrdr_tools::Shell::Posix => {
            format!("!yes {line} | head -n {RECORDS}")
        }
        hrdr_tools::Shell::PowerShell => {
            format!("![Console]::Write((('{line}' + [char]10) * {RECORDS}))")
        }
    };
    h.type_str(&command);
    h.press(KeyCode::Enter);
    assert!(h.app.user_shell.is_some(), "the command is tracked");

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let done = h
            .app
            .background_tasks
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.kind == hrdr_tools::BackgroundKind::Command && t.done);
        if done {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the command never finished — the pipes may have backed up and deadlocked"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let (id, log_len, result) = {
        let tasks = h.app.background_tasks.lock().unwrap();
        let t = tasks
            .iter()
            .find(|t| t.kind == hrdr_tools::BackgroundKind::Command)
            .expect("the command's entry");
        (
            t.id,
            t.log.len(),
            t.result.clone().expect("the command finished"),
        )
    };
    // `COMMAND_LOG_MAX_BYTES` in hrdr-tools: the ring the live log is kept in.
    assert!(
        log_len <= 64 * 1024,
        "the live log is ring-bounded, not the whole {}-byte output: {log_len} bytes",
        payload.len()
    );
    assert!(
        result.len() < 32_000,
        "the reported result is bounded: {} bytes",
        result.len()
    );
    assert!(
        result.contains("[exit status: 0]"),
        "the result is the run's own report, not an empty body: {result:?}"
    );
    assert!(log_len > 0, "the live log streamed the output");
    // The run spilled its full output to one spool file under the tool output
    // dir; the report itself is the bounded head/tail view with the spool
    // pointer intact.
    let spools: Vec<_> = std::fs::read_dir(hrdr_tools::tool_output_dir())
        .expect("output spool directory exists")
        .map(|entry| entry.expect("read output spool entry"))
        .collect();
    assert_eq!(
        spools.len(),
        1,
        "the run wrote exactly one output spool (#{id})"
    );
    let spool_path = spools[0].path();
    let expected_pointer = format!("saved to {}", hrdr_tools::display_path(&spool_path, true));
    assert!(
        result.contains("full output (") && result.contains(&expected_pointer),
        "the delivered result keeps the spool pointer {expected_pointer:?}: {result:?}"
    );
    let saved = std::fs::read(&spool_path).expect("read complete output spool");
    assert_eq!(
        saved.len(),
        payload.len(),
        "all generated bytes were drained"
    );
    assert_eq!(
        saved.iter().filter(|&&byte| byte == b'\n').count(),
        RECORDS,
        "all generated records reached the spool"
    );
    assert!(
        saved == payload.as_bytes(),
        "the spool preserves exact output"
    );
}

/// A double Esc cancels a running `!command`: its background entry is marked
/// cancelled (so the result is never delivered), its supervisor kills the child,
/// the cancellation note commits to history, and the slot frees for the next
/// command.
#[tokio::test]
async fn esc_cancels_a_running_user_shell_command() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.type_str("!sleep 30");
    h.press(KeyCode::Enter);
    assert!(h.app.user_shell.is_some(), "the command is tracked");
    let id = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .map(|t| t.id)
        .expect("the command registered a background entry");

    h.press(KeyCode::Esc);
    assert!(h.app.user_shell.is_some(), "the first Esc only arms");
    h.press(KeyCode::Esc);
    assert!(
        h.app.user_shell.is_none(),
        "the second Esc cleared the slot"
    );
    let cancelled = {
        let tasks = h.app.background_tasks.lock().unwrap();
        let t = tasks.iter().find(|t| t.id == id).expect("the entry");
        (t.cancelled, t.finished_at.is_some(), t.result.clone())
    };
    assert!(cancelled.0, "the entry is marked cancelled");
    assert!(cancelled.1, "the cancel stamped its finish time");
    assert!(
        cancelled.2.is_none(),
        "a cancelled command never settles a result to deliver: {:?}",
        cancelled.2
    );
    // Cancelling still autosaves the session (the old path reserved an id up
    // front; the detached path mints it on the autosave instead).
    h.app.autosave();
    h.app.await_saves().await.expect("saves should succeed");
    assert!(
        h.app.state().id.is_some(),
        "a cancelled !command still leaves a saved session"
    );
    let noted = h.app.agent.try_lock().is_ok_and(|a| {
        a.messages_owned().iter().any(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.contains("cancelled"))
        })
    });
    assert!(noted, "the cancellation note landed with the cancel");

    // The slot is free: a new command runs fine.
    h.type_str("!echo after-cancel");
    h.press(KeyCode::Enter);
    assert!(h.app.user_shell.is_some(), "a new command is accepted");
}

/// Esc-Esc cancels a turn whose *model-driven* tool is mid-flight: the batch
/// guard aborts the spawned tool task (a dropped `JoinHandle` alone would just
/// detach it), the shell tool's future drops, and `kill_on_drop` kills the
/// child — so the `touch` behind a `sleep 3` never fires. Without the abort
/// the spawned task would keep running to its own five-minute timeout and the
/// marker would appear ~3s after the tool started; the assert below waits past
/// that deadline, so a detached task fails it.
#[tokio::test]
async fn esc_esc_cancels_a_turn_mid_tool_call_and_aborts_the_tool_task() {
    if no_user_shell() {
        return;
    }
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "shell".to_string(),
            args: r#"{"command":"sleep 3; touch batch-cancel-marker"}"#.to_string(),
        },
        // Consumed only if the turn survived the cancel: the follow-up round's
        // request for another completion.
        MockReply::Text("the cancel should have prevented this".to_string()),
    ])
    .await;
    let marker = h._tmp.path().join("batch-cancel-marker");

    // Start the turn, but do NOT pump to idle — the tool runs for 3s.
    h.type_str("run the sleep");
    h.press(KeyCode::Enter);

    // Wait until the shell tool is actually in flight: its `ToolStart` has
    // landed and been applied to the app's transcript (open, not done).
    h.await_tool_start("shell").await;
    // Let the child actually spawn before cancelling.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    h.press(KeyCode::Esc);
    h.press(KeyCode::Esc);
    assert!(!h.app.running(), "the turn was cancelled");
    // Await the aborted turn task so its future — and with it the batch guard
    // — is dropped before we check the marker.
    h.app.reap_cancelled_turn().await;

    // Well past the `sleep 3` deadline: if the tool task had been detached
    // instead of aborted, its `touch` would have landed by now.
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    assert!(
        !marker.exists(),
        "the tool task was aborted, not detached — the child must not survive \
         the cancel: {} exists",
        marker.display()
    );

    // The open tool block settles as a failed call (the same repair a resumed
    // session gets), not a live spinner.
    let settled = h.app.transcript().iter().any(|e| {
        matches!(&e.kind, EntryKind::Tool { name, done, ok, .. }
            if name == "shell" && *done && !*ok)
    });
    assert!(settled, "the cancelled tool block settled as failed");
}

/// Ctrl+Enter delivers the whole queue at once, in a turn that starts
/// immediately: the composer goes in as a steer, the turn in flight is
/// interrupted, and everything queued reaches the model in the next request —
/// none of it lost between the abort and the relaunch. The detachable `shell`
/// call is parked rather than waited for, so the flush is immediate.
#[tokio::test]
async fn ctrl_enter_flushes_every_queued_message_into_a_turn_started_at_once() {
    if no_user_shell() {
        return;
    }
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "shell".to_string(),
            args: r#"{"command":"sleep 2; touch parked-marker; echo parked-output"}"#.to_string(),
        },
        MockReply::Text("after the flush".to_string()),
    ])
    .await;
    let marker = h._tmp.path().join("parked-marker");

    // Start the turn, but do NOT pump to idle — the tool runs for 1s.
    h.type_str("run the sleep");
    h.press(KeyCode::Enter);
    h.await_tool_start("shell").await;
    // Let the child actually spawn before interrupting.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    // Two messages typed while the model works: both queue (adjacent human
    // steers merge), and the flush sends them together.
    h.type_str("first queued");
    h.press(KeyCode::Enter);
    h.type_str("second queued");
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.steering_len_for_test(),
        1,
        "both lines are one queued message"
    );

    h.ctrl_enter().await;

    // The turn starts now: the detachable call is parked, not waited for.
    assert!(h.app.running(), "the flush launched its turn immediately");
    let parked = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Tool)
        .cloned()
        .expect("the shell call was parked");
    assert!(
        !parked.done,
        "a detachable call is not waited for: {parked:?}"
    );
    assert!(
        !marker.exists(),
        "its command is still running, as a parked call should be"
    );

    // The relaunched turn answers and ends.
    h.pump().await;
    assert_eq!(
        h.app.steering_len_for_test(),
        0,
        "the queue was handed to the new turn"
    );

    // Both messages reached the model, in the request that started that turn.
    let bodies = h._mock.bodies();
    assert!(
        bodies.len() >= 2,
        "one request per turn: {} bodies",
        bodies.len()
    );
    assert!(
        bodies[1].contains("first queued") && bodies[1].contains("second queued"),
        "both queued messages were sent: {}",
        bodies[1]
    );
    assert!(
        h.app.transcript().iter().any(|e| matches!(
            &e.kind,
            EntryKind::User(t) if t.contains("first queued") && t.contains("second queued")
        )),
        "and both are shown as delivered"
    );
    assert!(
        h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Assistant(t) if t.contains("after the flush"))),
        "the flushed turn ran to its reply"
    );

    // The parked call finishes on its own schedule: wait for its entry rather
    // than sleeping a fixed time.
    let entry = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let settled = h
                .app
                .background_tasks
                .lock()
                .unwrap()
                .iter()
                .find(|t| t.kind == hrdr_tools::BackgroundKind::Tool && t.done)
                .cloned();
            if let Some(entry) = settled {
                break entry;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the parked call finished within 20s");

    assert!(
        marker.exists(),
        "the parked shell command ran to completion: {} is missing",
        marker.display()
    );
    assert!(
        !entry.cancelled,
        "nobody cancelled the parked call: {entry:?}"
    );
    assert_eq!(
        entry.tool_id.as_deref(),
        Some("call_0"),
        "the entry carries the call id the repair matches on"
    );
    assert!(
        entry.label.starts_with("shell: ") && entry.label.contains("sleep 2"),
        "labelled like the call it came from: {}",
        entry.label
    );
    let result = entry.result.as_deref().unwrap_or_default();
    assert!(
        result.contains("parked-output"),
        "the call's own output is the entry's result: {result}"
    );
}

/// The block of the call a flush's turn left running, read off the main
/// transcript: `(done, ok, result)`.
fn tool_block(h: &Harness, call_id: &str) -> (bool, bool, String) {
    h.app
        .transcript()
        .iter()
        .find_map(|e| match &e.kind {
            EntryKind::Tool {
                id,
                done,
                ok,
                result,
                ..
            } if id == call_id => Some((*done, *ok, result.clone())),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool block `{call_id}`"))
}

/// Bring the panes up to date — what every frame does — until the block of
/// `call_id` is settled, and return it as [`tool_block`] reads it.
async fn await_tool_block_settled(h: &mut Harness, call_id: &str) -> (bool, bool, String) {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            h.app.sync_panes();
            let block = tool_block(h, call_id);
            if block.0 {
                break block;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the parked call's block settled within 20s")
}

/// A flush parks the running `shell` call rather than stopping it, and its
/// block says so: it stays running, not failed, while the call works in the
/// background, and it settles with what the call printed once it exits. That
/// result is in the session's jsonl, so a resume shows it too.
#[tokio::test]
async fn a_parked_call_keeps_its_block_running_and_settles_it_with_its_result() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "shell".to_string(),
            args: r#"{"command":"sleep 3; echo parked-output"}"#.to_string(),
        },
        MockReply::Text("after the flush".to_string()),
    ])
    .await;

    h.type_str("run the sleep");
    h.press(KeyCode::Enter);
    h.await_tool_start("shell").await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    h.type_str("queued");
    h.ctrl_enter().await;

    let (done, _, result) = tool_block(&h, "call_0");
    assert!(
        !done,
        "the parked call is still running, so its block is too: {result:?}"
    );

    h.pump().await;
    let (_, ok, result) = await_tool_block_settled(&mut h, "call_0").await;
    assert!(ok, "the command succeeded: {result}");
    assert!(
        result.contains("parked-output"),
        "the block carries what the call printed: {result}"
    );

    h.app.autosave();
    h.save_drain().await;
    let id = h.app.state().id.clone().expect("the session was saved");
    let loaded =
        hrdr_app::Session::load(&h.app.current_cwd(), &id, true).expect("session file written");
    assert!(
        loaded.state.transcript.iter().any(|e| matches!(
            &e.kind,
            EntryKind::Tool { id, done: true, ok: true, result, .. }
                if id == "call_0" && result.contains("parked-output")
        )),
        "the jsonl holds the parked call's end: {:?}",
        loaded.state.transcript
    );
}

/// A parked call cancelled while it runs (`task_cancel`, the background panel)
/// settles its block as failed, saying so, rather than leaving it running.
#[tokio::test]
async fn a_cancelled_parked_call_settles_its_block_as_cancelled() {
    if no_user_shell() {
        return;
    }
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "shell".to_string(),
            args: r#"{"command":"sleep 30"}"#.to_string(),
        },
        MockReply::Text("after the flush".to_string()),
    ])
    .await;

    h.type_str("run the sleep");
    h.press(KeyCode::Enter);
    h.await_tool_start("shell").await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    h.type_str("queued");
    h.ctrl_enter().await;
    h.pump().await;

    let id = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Tool)
        .map(|t| t.id)
        .expect("the shell call was parked");
    hrdr_tools::cancel_background_task(&h.app.background_tasks, id, std::time::SystemTime::now())
        .expect("the parked entry is there to cancel");

    let (_, ok, result) = await_tool_block_settled(&mut h, "call_0").await;
    assert!(!ok, "a cancelled call did not succeed: {result}");
    assert_eq!(result, format!("[background task #{id} cancelled]"));
}

/// A server that numbers its calls per response gives the flush turn's call
/// the parked call's id. Esc kills that later call: its block settles as
/// failed at once, and the parked call's block — same id — keeps running and
/// settles with its own result.
#[tokio::test]
async fn a_killed_call_reusing_a_parked_call_s_id_settles_only_its_own_block() {
    if no_user_shell() {
        return;
    }
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "shell".to_string(),
            args: r#"{"command":"sleep 3; echo parked-output"}"#.to_string(),
        },
        MockReply::ToolCall {
            name: "shell".to_string(),
            args: r#"{"command":"sleep 30"}"#.to_string(),
        },
    ])
    .await;

    h.type_str("run the sleep");
    h.press(KeyCode::Enter);
    h.await_tool_start("shell").await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    h.type_str("queued");
    h.ctrl_enter().await;

    let blocks = |h: &Harness| -> Vec<(bool, bool, String)> {
        h.app
            .transcript()
            .iter()
            .filter_map(|e| match &e.kind {
                EntryKind::Tool {
                    id,
                    done,
                    ok,
                    result,
                    ..
                } if id == "call_0" => Some((*done, *ok, result.clone())),
                _ => None,
            })
            .collect()
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while blocks(&h).len() < 2 {
            let msg = h.rx.recv().await.expect("turn channel closed");
            h.app.on_turn_msg(msg);
        }
    })
    .await
    .expect("the flush turn's call started within 10s");

    h.app.cancel_turn();
    let now = blocks(&h);
    assert!(!now[0].0, "the parked call is still running: {now:?}");
    assert!(
        now[1].0 && !now[1].1,
        "the killed call settled as failed: {now:?}"
    );

    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            h.app.sync_panes();
            if blocks(&h)[0].0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the parked call's block settled within 20s");
    let settled = blocks(&h);
    assert!(
        settled[0].1 && settled[0].2.contains("parked-output"),
        "the parked block has its own result: {settled:?}"
    );
    assert!(
        !settled[1].1 && !settled[1].2.contains("parked-output"),
        "the killed block kept its own: {settled:?}"
    );
}

/// A detachable tool that takes its time and then fails — the shape of a web
/// fetch or an MCP call that errors after the flush has parked it.
struct SlowFailingTool;

#[async_trait::async_trait]
impl hrdr_tools::Tool for SlowFailingTool {
    fn name(&self) -> &'static str {
        "slow_failing"
    }
    fn description(&self) -> &'static str {
        "wait, then fail"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }
    fn detachable(&self) -> bool {
        true
    }
    async fn execute(
        &self,
        _args: serde_json::Value,
        _ctx: &hrdr_tools::ToolContext,
    ) -> anyhow::Result<String> {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        anyhow::bail!("the far end refused")
    }
}

/// A parked call that fails settles its block as failed, with its error — the
/// same `ok` the call would have had finishing inside its turn.
#[tokio::test]
async fn a_parked_call_that_fails_settles_its_block_as_failed() {
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "slow_failing".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("after the flush".to_string()),
    ])
    .await;
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowFailingTool)),
        "the test tool is registered on the main agent"
    );

    h.type_str("run the slow tool");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_failing").await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    h.type_str("queued");
    h.ctrl_enter().await;
    assert!(
        !tool_block(&h, "call_0").0,
        "the parked call is still running"
    );

    h.pump().await;
    let (_, ok, result) = await_tool_block_settled(&mut h, "call_0").await;
    assert!(!ok, "the call failed, so its block does: {result}");
    assert!(
        result.contains("the far end refused"),
        "the block carries the call's error: {result}"
    );
}

/// A tool that takes its time and is **not** detachable — the
/// `write`-with-a-slow-hook shape, without needing a hook.
struct SlowMarkerTool {
    marker: std::path::PathBuf,
    delay: std::time::Duration,
}

#[async_trait::async_trait]
impl hrdr_tools::Tool for SlowMarkerTool {
    fn name(&self) -> &'static str {
        "slow_marker"
    }
    fn description(&self) -> &'static str {
        "wait, then write a marker file"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }
    async fn execute(
        &self,
        _args: serde_json::Value,
        _ctx: &hrdr_tools::ToolContext,
    ) -> anyhow::Result<String> {
        tokio::time::sleep(self.delay).await;
        std::fs::write(&self.marker, "ran")?;
        Ok("wrote the marker".to_string())
    }
}

/// A call that cannot detach is **waited out**, not killed: the flush holds the
/// next turn until its tool finishes, so a `write` in flight never overlaps the
/// model's next request. Its entry settles with its result, which that turn is
/// then handed, and the composer text that triggered the flush rides with it.
#[tokio::test]
async fn a_non_detachable_call_is_waited_out_before_the_flush_turn_starts() {
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "slow_marker".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("after the wait".to_string()),
    ])
    .await;
    let marker = h._tmp.path().join("slow-marker");
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowMarkerTool {
                marker: marker.clone(),
                delay: std::time::Duration::from_secs(1),
            })),
        "the test tool is registered on the main agent"
    );

    h.type_str("run the slow tool");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_marker").await;
    // Let the tool body actually start before interrupting.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    // The chord submits this and then has to wait for the tool before it can
    // start the turn that carries it.
    h.type_str("flush me");
    h.ctrl_enter().await;

    assert!(
        marker.exists(),
        "the call was waited out, not killed: {} is missing",
        marker.display()
    );
    let waited = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Tool)
        .cloned()
        .expect("the waited-out call is registered");
    assert_eq!(waited.label, "slow_marker", "a wait-out has a bare label");
    assert!(waited.done, "it finished before the flush launched");
    assert!(
        waited
            .result
            .as_deref()
            .is_some_and(|r| r.contains("wrote the marker")),
        "and its result is kept: {waited:?}"
    );
    let (done, ok, result) = tool_block(&h, "call_0");
    assert!(
        done && ok && result.contains("wrote the marker"),
        "its block settled with what it returned: {result:?}"
    );
    assert!(
        h.app.running(),
        "the flush's turn started once the call finished"
    );

    h.pump().await;

    // Both the queued message and the waited-out call's result reached the
    // model in that turn's request, so neither was lost to the interrupt.
    let bodies = h._mock.bodies();
    assert!(bodies.len() >= 2, "one request per turn: {}", bodies.len());
    assert!(
        bodies[1].contains("flush me"),
        "the composer text was delivered: {}",
        bodies[1]
    );
    assert!(
        bodies[1].contains("wrote the marker"),
        "the waited-out call's result was delivered: {}",
        bodies[1]
    );
}

/// An empty composer and an empty queue is a no-op: there is nothing to
/// deliver, so the running turn is left alone rather than restarted.
#[tokio::test]
async fn ctrl_enter_with_nothing_to_deliver_does_not_interrupt() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);

    h.ctrl_enter().await;

    assert!(
        h.app.running(),
        "an empty queue and composer must not interrupt the turn"
    );
    assert_eq!(h.app.steering_len_for_test(), 0);
}

/// While the agent is compacting there is no turn to interrupt and the
/// conversation it is rewriting is not something to launch a turn on top of:
/// the chord is a no-op, and the queue is left exactly as it was.
#[tokio::test]
async fn ctrl_enter_is_a_no_op_while_compacting() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .registry
        .update(hrdr_agent::MAIN_KEY, |e| e.compacting = true);

    h.type_str("still queued");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.steering_len_for_test(), 1, "the message is queued");

    h.ctrl_enter().await;

    assert!(h.app.compacting(), "nothing stopped the compaction");
    assert!(!h.app.running(), "and nothing launched a turn");
    assert_eq!(h.app.steering_len_for_test(), 1, "the queue is untouched");
}

/// The chord is taken before the editor, so vim Insert gets it too — where
/// Enter is a newline and the engine would insert one. With nothing running the
/// chord simply sends, exactly as Enter would.
#[tokio::test]
async fn ctrl_enter_works_from_vim_insert() {
    let mut h = Harness::new(vec![MockReply::Text("got it".to_string())]).await;
    h.app.editor = Box::new(hrdr_editor::VimEngine::new());
    let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    h.app.on_key(key('i'));
    assert!(h.app.editor.is_insert(), "i entered Insert");
    for c in "vim queued".chars() {
        h.app.on_key(key(c));
    }
    assert_eq!(h.app.editor.content().trim_end(), "vim queued");

    h.ctrl_enter().await;

    assert_eq!(
        h.app.editor.content().trim_end(),
        "",
        "the chord sent the draft; it did not edit it into a newline"
    );
    h.pump().await;
    assert!(
        h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t.trim_end() == "vim queued")),
        "and the message ran as a turn"
    );
}

/// A flush between its abort and its relaunch owns the queue. The idle
/// background-delivery wake must not act on a call that finishes inside that
/// window — a waited-out call lands exactly there — or it would launch a turn of
/// its own and take the messages the flush is holding.
#[tokio::test]
async fn a_background_completion_cannot_steal_the_flush_queue() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 1,
            kind: hrdr_tools::BackgroundKind::Tool,
            label: "slow_marker".to_string(),
            done: true,
            result: Some("wrote it".to_string()),
            ..Default::default()
        });

    h.app.set_flush_in_flight_for_test(true);
    h.app.maybe_deliver_background();
    assert!(
        !h.app.running(),
        "the wake left the queue for the flush's own turn"
    );

    // Once the flush is over the wake does what it always did.
    h.app.set_flush_in_flight_for_test(false);
    h.app.maybe_deliver_background();
    assert!(
        h.app.running(),
        "with nothing holding it back it wakes the model"
    );
}

/// The chord acts on the focused pane: on a live sub-agent's pane the composer
/// goes to *that* agent, and main's turn and queue are untouched. A sub-agent's
/// turn is its delegated run, so it is not interrupted — its own loop drains the
/// queue at its next round.
#[tokio::test]
async fn ctrl_enter_sends_to_the_focused_subagent_and_leaves_main_alone() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("for main");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.pending().len(), 1, "main has a queued message");

    let sub_key = h.app.registry.next_id();
    register_subagent_with_tool(&mut h.app, sub_key, "sub-call", "ok");
    h.app.registry.update(sub_key, |e| {
        e.running = true;
        e.done = false;
    });
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(sub_key));

    h.type_str("for the sub");
    h.ctrl_enter().await;

    assert!(
        h.app
            .registry
            .pending(sub_key)
            .iter()
            .any(|m| m.contains("for the sub")),
        "the focused sub-agent's queue got it"
    );
    assert_eq!(
        h.app.pending().len(),
        1,
        "main's queue is untouched: {:?}",
        h.app.pending()
    );
    assert!(h.app.running(), "and main's turn was not interrupted");
}

/// `/commands` opens a picker of the discovered commands; Enter inserts the
/// `:name ` invocation into the input and hands the cursor back.
#[tokio::test]
async fn commands_picker_inserts_the_invocation() {
    let mut h = Harness::new(vec![]).await;
    let dir = std::path::PathBuf::from(h.app.current_cwd()).join(".hrdr/commands");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("ship.md"),
        "---\ndescription: release checklist\n---\nGo.",
    )
    .unwrap();

    h.submit("/commands").await;
    assert!(
        h.app.command_selector.is_some(),
        "/commands opens the picker"
    );
    let screen = h.render();
    assert!(screen.contains(":ship"), "command listed:\n{screen}");
    assert!(
        screen.contains("release checklist"),
        "description column:\n{screen}"
    );

    h.press(KeyCode::Enter);
    assert!(h.app.command_selector.is_none(), "Enter closes the picker");
    assert_eq!(
        h.app.editor.content(),
        ":ship ",
        "the invocation lands in the input, ready for arguments"
    );
}

/// A skill bundle is invocable exactly like a command: it completes in the `:`
/// popup, it is in the `/commands` picker labelled as a skill, and submitting
/// `:name` sends the bundle's body — with the base-directory footer, without
/// which every relative path the body names resolves against the wrong
/// directory.
#[tokio::test]
async fn a_skill_bundle_completes_and_expands_like_a_command() {
    let mut h = Harness::new(vec![MockReply::Text("filled".to_string())]).await;
    let cwd = std::path::PathBuf::from(h.app.current_cwd());
    let bundle = cwd.join(".hrdr/skills/pdf-fill");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(
        bundle.join("SKILL.md"),
        "---\nname: pdf-fill\ndescription: fill in a PDF form\n---\nRun scripts/fill.py.",
    )
    .unwrap();
    // The App cache was built before the file existed — refresh it the way
    // /reload and a cwd change do.
    h.app.skills = hrdr_app::discover_skills(&cwd, h.app.project_instructions);

    h.type_str(":pdf");
    let screen = h.render();
    assert!(
        screen.contains(":pdf-fill"),
        "popup lists the skill:\n{screen}"
    );
    assert!(
        screen.contains("fill in a PDF form"),
        "popup shows the description:\n{screen}"
    );
    for _ in 0..4 {
        h.press(KeyCode::Backspace);
    }

    h.submit("/commands").await;
    let screen = h.render();
    assert!(
        screen.contains(":pdf-fill"),
        "the picker lists it too:\n{screen}"
    );
    assert!(
        screen.contains("skill · fill in a PDF form"),
        "…marked as a skill, not a command:\n{screen}"
    );
    h.press(KeyCode::Esc);

    h.submit(":pdf-fill and use the sample data").await;
    let user = h
        .app
        .state()
        .messages
        .iter()
        .find(|m| m.role == hrdr_agent::MessageRole::User)
        .and_then(|m| m.content.clone())
        .unwrap_or_default();
    assert!(user.contains("Run scripts/fill.py."), "{user}");
    assert!(user.contains("and use the sample data"), "appended: {user}");
    // Compare the footer as a path, not as text: Windows hands a temp dir back
    // in its 8.3 short form (`C:\Users\RUNNER~1\…`) through one lookup and its
    // long form through another, so the two spellings of this one directory
    // differ as strings while naming the same place. Canonicalizing both sides
    // keeps the assertion's teeth — a footer pointing anywhere else still fails.
    let footer = user
        .lines()
        .find_map(|l| l.strip_prefix("Base directory for this skill: "))
        .unwrap_or_else(|| panic!("no base-directory footer:\n{user}"));
    assert_eq!(
        std::fs::canonicalize(footer).unwrap(),
        std::fs::canonicalize(&bundle).unwrap(),
        "the footer names the bundle directory:\n{user}"
    );
}

/// A bundle that failed validation still gets a row in `/commands`, carrying
/// the reason — "my skill is not showing up" has to be answerable from the
/// screen rather than from reading the source.
#[tokio::test]
async fn the_commands_picker_shows_an_invalid_skill_with_its_reason() {
    let mut h = Harness::new(vec![]).await;
    let cwd = std::path::PathBuf::from(h.app.current_cwd());
    let bundle = cwd.join(".hrdr/skills/broken");
    std::fs::create_dir_all(&bundle).unwrap();
    // `name:` disagreeing with the directory: an authoring mistake discovery
    // refuses to guess at, so the bundle is skipped and the reason kept.
    std::fs::write(
        bundle.join("SKILL.md"),
        "---\nname: mismatch\ndescription: d\n---\nBody.",
    )
    .unwrap();

    h.submit("/commands").await;
    // The invalid rows sort last, behind every built-in command — filter to it.
    h.type_str("broken");
    let screen = h.render();
    assert!(screen.contains(":broken"), "the row is listed:\n{screen}");
    assert!(
        screen.contains("invalid skill: `name` is `mismatch`"),
        "…marked invalid, with the reason on the row (the tail of a long reason \
         is elided to the row width):\n{screen}"
    );
}

/// A namespaced command is reachable end to end: `.hrdr/commands/git/commit.md`
/// completes as `:git/commit` in the popup, is offered under that name by the
/// `/commands` picker, and expands on submit — including when the user spells
/// the separator `.` instead of `/`.
#[tokio::test]
async fn a_namespaced_command_completes_picks_and_expands() {
    let mut h = Harness::new(vec![MockReply::Text("committed".to_string())]).await;
    let cwd = std::path::PathBuf::from(h.app.current_cwd());
    let dir = cwd.join(".hrdr/commands/git");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("commit.md"),
        "---\ndescription: commit the tree\n---\nStage and commit.",
    )
    .unwrap();
    // The App cache was built before the file existed — refresh it the way
    // /reload and a cwd change do.
    h.app.commands = hrdr_app::discover_commands(&cwd, h.app.project_instructions);

    h.type_str(":git");
    let screen = h.render();
    assert!(
        screen.contains(":git/commit"),
        "the popup offers the namespaced name:\n{screen}"
    );
    assert!(
        screen.contains("commit the tree"),
        "…with its description:\n{screen}"
    );
    for _ in 0..4 {
        h.press(KeyCode::Backspace);
    }

    h.submit("/commands").await;
    h.type_str("git/commit");
    let screen = h.render();
    assert!(
        screen.contains(":git/commit"),
        "the picker lists it too:\n{screen}"
    );
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.editor.content(),
        ":git/commit ",
        "the picker inserts the canonical `/` spelling"
    );
    h.app.editor.set_content("");

    // `.` is an accepted spelling of the separator, so this reaches the same file.
    h.submit(":git.commit now").await;
    let user = h
        .app
        .state()
        .messages
        .iter()
        .find(|m| m.role == hrdr_agent::MessageRole::User)
        .and_then(|m| m.content.clone())
        .unwrap_or_default();
    assert!(
        user.contains("Stage and commit.\n\nnow"),
        "the body expands, with the trailing text appended: {user}"
    );
}

/// A transcript whose cumulative wrapped-row count exceeds `u16::MAX` must not
/// have its scroll math wrap around: `draw_transcript` keeps that accumulator
/// in `usize` to avoid overflow, but the cast down to ratatui's `u16`-only
/// scroll type has to saturate, not truncate.
///
/// Regression: `let total = *cum.last().unwrap_or(&0) as u16;` (and the other
/// cast sites) truncated instead of clamping, so a transcript taller than
/// 65535 rows wrapped `max_scroll` back down to a small, unrelated number —
/// snapping the scrollbar near the top of a long session instead of pinning
/// it near the bottom.
#[tokio::test]
async fn a_transcript_taller_than_u16_max_rows_does_not_wrap_the_scroll_math() {
    let mut h = Harness::new(vec![]).await;
    // A high cap so the transcript really does grow past 65535 rows instead
    // of being pruned back down.
    h.app.scrollback = 1_000_000;
    for i in 0..40_000 {
        h.app.push_entry(Entry::system(format!("line {i}")));
    }

    h.render(); // drives draw_transcript, which recomputes app.max_scroll

    assert!(
        h.app.max_scroll > 60_000,
        "max_scroll should saturate near u16::MAX for a transcript this tall, got {}",
        h.app.max_scroll
    );
}

/// A block whose entry has not changed is **reused**, not rebuilt — and a block
/// whose entry *has* changed is rebuilt.
///
/// This is the whole reason a long session stays responsive. A frame used to cost
/// the entire transcript: every entry's rows were re-cloned, re-measured, and then
/// handed to a `Paragraph` that re-wrapped the lot from the top and threw away
/// everything above the scroll. At a thousand entries that was ~26ms per frame —
/// and a frame is drawn on every keystroke — while past the old cache's 1024-entry
/// cap it collapsed to ~120ms, because each frame evicted what the next one needed.
///
/// Now each block is laid out once and shared by `Rc`, so a frame that changes
/// nothing hands the same rows back. Pointer identity is the proof: same pointer,
/// no re-render.
#[tokio::test]
async fn an_unchanged_block_is_reused_not_rerendered() {
    let mut h = Harness::new(vec![]).await;
    for i in 0..50 {
        h.app.push_entry(Entry::user(format!("message {i}")));
    }
    h.render();
    let first: Vec<Option<usize>> = (1..=50)
        .map(|idx| crate::ui::block_cache_ptr(h.app.render_cache_id, idx))
        .collect();
    assert!(
        first.iter().all(Option::is_some),
        "every entry should have been laid out once"
    );

    // A frame that changes nothing must not lay anything out again.
    h.render();
    let second: Vec<Option<usize>> = (1..=50)
        .map(|idx| crate::ui::block_cache_ptr(h.app.render_cache_id, idx))
        .collect();
    assert_eq!(first, second, "an idle frame must reuse every block");

    // Growing one entry — what streaming does, a token at a time — rebuilds that
    // block and leaves every other one alone.
    if let Some(EntryKind::User(text)) = h
        .app
        .panes
        .main_mut()
        .transcript_mut()
        .get_mut(10)
        .map(|e| &mut e.kind)
    {
        text.push_str(" and more");
    }
    h.app
        .panes
        .main_mut()
        .transcript_mut()
        .get_mut(10)
        .unwrap()
        .refresh_hash();
    h.render();
    let third: Vec<Option<usize>> = (1..=50)
        .map(|idx| crate::ui::block_cache_ptr(h.app.render_cache_id, idx))
        .collect();
    assert_ne!(
        second[9], third[9],
        "the entry that changed must be laid out again"
    );
    for (i, (before, after)) in second.iter().zip(&third).enumerate() {
        if i != 9 {
            assert_eq!(before, after, "entry {} was rebuilt for nothing", i + 1);
        }
    }
}

#[tokio::test]
async fn path_style_completion_labels_preserve_rank_exactness_and_acceptance() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    // Seed the walker's raw index so this tests presentation, not filesystem walking.
    let paths = ["nested/file.rs", "nested/deeper/", "other/nested.txt"];
    h.app.file_index = paths
        .iter()
        .map(|p| (p.to_string(), p.to_ascii_lowercase()))
        .collect();
    h.app.file_index_cwd = Some(std::path::PathBuf::from(h.app.current_cwd()));
    for prefix in ["@", "/add ", "/edit "] {
        for style in [false, true] {
            h.app.editor.set_content(&format!("{prefix}nested"));
            h.app.suppress_completions = false;
            let warm = h.app.active_completions().unwrap();
            assert_eq!(
                warm.items
                    .iter()
                    .map(|item| item.insertion.as_str())
                    .collect::<Vec<_>>(),
                ["other/nested.txt", "nested/deeper/", "nested/file.rs"]
            );
            h.render();
            hrdr_agent::persist_setting(
                "unix_style_paths",
                hrdr_agent::ConfigValue::Bool(style),
                false,
            )
            .unwrap();
            h.app.apply_config_reload(true);
            let comp = h.app.active_completions().unwrap();
            assert_eq!(comp.items, warm.items);
            assert_eq!(
                h.app
                    .file_index
                    .iter()
                    .map(|(p, _)| p.as_str())
                    .collect::<Vec<_>>(),
                paths
            );
            let screen = h.render();
            for item in &comp.items {
                assert!(item.is_filesystem_path);
                let expected = if cfg!(windows) && !style {
                    item.insertion.replace('/', "\\")
                } else {
                    item.insertion.clone()
                };
                assert!(
                    screen.contains(&expected),
                    "missing {expected:?}:\n{screen}"
                );
            }
            for (idx, item) in comp.items.iter().enumerate() {
                h.app.editor.set_content(&format!("{prefix}nested"));
                h.app.suppress_completions = false;
                h.app.completion_idx = idx;
                assert!(!h.app.completion_is_exact(&comp, idx));
                h.press(KeyCode::Tab);
                let space = if prefix == "@" && item.insertion.ends_with('/') {
                    ""
                } else {
                    " "
                };
                assert_eq!(
                    h.app.editor.content(),
                    format!("{prefix}{}{space}", item.insertion)
                );
                assert!(h.app.completion_is_exact(&comp, idx));
            }
        }
    }
    // A style flip also restyles an unchanged cache, without adding style to its key.
    h.app.editor.set_content("@nested");
    h.app.suppress_completions = false;
    h.app.cfg.unix_style_paths = true;
    let warm = h.app.active_completions().unwrap();
    h.render();
    h.app.cfg.unix_style_paths = false;
    let screen = h.render();
    let expected = if cfg!(windows) {
        r"nested\file.rs"
    } else {
        "nested/file.rs"
    };
    assert!(screen.contains(expected), "{screen}");
    assert_eq!(h.app.active_completions().unwrap().items, warm.items);
    h.app.completion_idx = 2;
    h.press(KeyCode::Tab);
    assert_eq!(h.app.editor.content(), "@nested/file.rs ");
}

#[tokio::test]
async fn path_style_completion_nonpath_rows_stay_verbatim() {
    use super::completion::{CompletionItem, CompletionKind, Completions};
    let mut h = Harness::new(vec![]).await;
    for style in [false, true] {
        h.app.cfg.unix_style_paths = style;
        for (input, insertion, kind) in [
            (
                "@ag",
                r"agent/team\name",
                CompletionKind::Mention { token_start: 0 },
            ),
            (":co", r":command/group\name", CompletionKind::Command),
            (
                "/model co",
                r"choice/group\name",
                CompletionKind::Arg { token_start: 7 },
            ),
        ] {
            for description in [r"description/with\slashes", ""] {
                h.app.editor.set_content(input);
                h.app.suppress_completions = false;
                h.app.completion_idx = 0;
                let item = CompletionItem::from((insertion.into(), description.into()));
                assert!(!item.is_filesystem_path);
                h.app.completion_cache = Some((
                    input.into(),
                    h.app.completion_generation,
                    Some(Completions {
                        kind: kind.clone(),
                        anchor_col: 0,
                        items: vec![item],
                    }),
                ));
                let screen = h.render();
                assert!(screen.contains(insertion), "{screen}");
                assert!(screen.contains(description), "{screen}");
                h.press(KeyCode::Tab);
                let prefix = if input.starts_with('@') {
                    "@"
                } else if input.starts_with('/') {
                    "/model "
                } else {
                    ""
                };
                assert_eq!(h.app.editor.content(), format!("{prefix}{insertion} "));
            }
        }
    }
}

/// A reload of a VALID config applies it and says so: the hot reload (the mtime
/// poll) names the file in the style the new config chose, and `/reload` shows
/// the manual notice.
#[tokio::test]
async fn a_successful_config_reload_applies_it_and_says_so() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let path = hrdr_agent::config_file_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    for style in [true, false] {
        std::fs::write(&path, format!("unix_style_paths = {style}\n")).unwrap();
        h.app.config_mtime = None;
        h.app.maybe_reload_config();
        assert_eq!(h.app.cfg.unix_style_paths, style, "the reload applied");
        let expected = hrdr_app::reload_hot_message(style);
        assert_eq!(h.app.toasts.last_body(), Some(expected.as_str()));

        std::fs::write(&path, format!("unix_style_paths = {}\n", !style)).unwrap();
        h.submit("/reload").await;
        assert_eq!(h.app.cfg.unix_style_paths, !style, "the reload applied");
        assert_eq!(h.app.toasts.last_body(), Some(hrdr_app::RELOAD_MANUAL_MSG));
    }
}

/// The trust gate's answer and the jail it applied are the session's: a config
/// reload must not reset `project_trusted` to its default or let a file's
/// sandbox setting unjail the session.
#[tokio::test]
async fn a_config_reload_keeps_the_trust_gate_answer_and_its_jail() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let path = hrdr_agent::config_file_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    h.app.cfg.apply_untrusted_jail();
    std::fs::write(&path, "sandbox = \"none\"\nunix_style_paths = false\n").unwrap();
    h.app.config_mtime = None;
    h.app.maybe_reload_config();
    assert!(!h.app.cfg.unix_style_paths, "the reload applied");
    assert!(
        !h.app.cfg.project_trusted,
        "the session's trust answer survives the reload"
    );
    assert_eq!(
        h.app.cfg.sandbox,
        hrdr_tools::SandboxMode::Jail,
        "the jail the gate applied survives the reload"
    );
    assert!(
        h.app.cfg.read_only,
        "the read-only jail posture survives the reload"
    );
    assert_eq!(
        h.app.cfg.session_sandbox,
        hrdr_tools::SandboxMode::Jail,
        "the session sandbox the jail displaced survives the reload"
    );
}

/// The hot reload end to end: a save the OS watcher sees reaches the UI loop
/// as `ConfigChanged` and applies the new config. The other reload tests call
/// `maybe_reload_config` themselves, which skips this link.
#[tokio::test]
async fn a_config_save_reaches_the_loop_through_the_watcher() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let path = hrdr_agent::config_file_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let before = h.app.cfg.unix_style_paths;
    let _watch = h.app.start_config_watch();
    // Let the OS watcher register before touching the file.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    std::fs::write(&path, format!("unix_style_paths = {}\n", !before)).unwrap();
    let mut pings = 0usize;
    let wait = async {
        loop {
            let msg = h.rx.recv().await.expect("turn channel closed");
            let is_config_changed = matches!(msg, TurnMsg::ConfigChanged);
            h.app.on_turn_msg(msg);
            if is_config_changed {
                pings += 1;
                if h.app.cfg.unix_style_paths == !before {
                    return;
                }
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), wait)
        .await
        .unwrap_or_else(|_| {
            panic!(
                "timed out waiting for the watcher's reload ping to apply \
                 unix_style_paths = {} (received {pings} ConfigChanged ping(s), \
                 current unix_style_paths = {}, last toast = {:?})",
                !before,
                h.app.cfg.unix_style_paths,
                h.app.toasts.last_body()
            )
        });

    assert_eq!(h.app.cfg.unix_style_paths, !before, "the save was applied");
    let expected = hrdr_app::reload_hot_message(!before);
    assert_eq!(h.app.toasts.last_body(), Some(expected.as_str()));
}

/// Regression: if a save creates/truncates the config file to 0 bytes and then
/// writes the new body within the same coarse filesystem mtime tick, a reload
/// that observed the empty file must NOT prevent the follow-up ping from
/// reloading once the bytes land.
#[tokio::test]
async fn config_reload_detects_length_change_within_same_mtime_tick() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let path = hrdr_agent::config_file_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let before = h.app.cfg.unix_style_paths;

    // Step 1: simulate a create/truncate landing before any bytes are written.
    std::fs::write(&path, "").unwrap();
    let tick = std::fs::metadata(&path).unwrap().modified().unwrap();
    h.app.maybe_reload_config();
    assert_eq!(
        h.app.cfg.unix_style_paths, before,
        "empty file keeps default"
    );
    assert_eq!(h.app.config_mtime, Some(tick));
    assert_eq!(h.app.config_len, Some(0));

    // Step 2: write the body and pin mtime back to `tick`, simulating a write
    // that finishes inside the same filesystem timestamp granularity.
    let body = format!("unix_style_paths = {}\n", !before);
    std::fs::write(&path, &body).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(tick)
        .unwrap();
    let meta = std::fs::metadata(&path).unwrap();
    assert_eq!(meta.modified().unwrap(), tick);
    assert_eq!(meta.len(), body.len() as u64);

    // Step 3: follow-up watcher ping must still reload because length changed.
    h.app.toasts = hjkl_holler::HollerBus::new();
    h.app.maybe_reload_config();
    assert_eq!(
        h.app.cfg.unix_style_paths, !before,
        "reload must fire when length changes within the same mtime tick"
    );
    assert_eq!(h.app.config_mtime, Some(tick));
    assert_eq!(h.app.config_len, Some(body.len() as u64));
    let expected = hrdr_app::reload_hot_message(!before);
    assert_eq!(h.app.toasts.last_body(), Some(expected.as_str()));

    // Step 4: once mtime and length both match, a duplicate ping is a no-op.
    h.app.toasts = hjkl_holler::HollerBus::new();
    h.app.maybe_reload_config();
    assert_eq!(h.app.toasts.last_body(), None);
}

#[tokio::test]
async fn config_diagnostic_path_style_reload_failures_keep_active_state() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let path = hrdr_agent::config_file_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    for active in [true, false] {
        std::fs::write(&path, format!("unix_style_paths = {active}\n")).unwrap();
        h.app.apply_config_reload(true);
        let dir = h.app.dir.clone();
        let bell = h.app.bell;
        for manual in [true, false] {
            for text in [
                format!(
                    "unix_style_paths = {}\nmax_tokens = 'C:\\reason\\unchanged'\n",
                    !active
                ),
                "unix_style_paths = 'false'\n".into(),
                "unix_style_paths = false\nbroken = [\n".into(),
                format!(
                    "unix_style_paths = {}\nsandbox_writable_roots = ['relative\\root']\n",
                    !active
                ),
            ] {
                std::fs::write(&path, &text).unwrap();
                let expected = hrdr_agent::AgentConfig::reload_checked(active)
                    .err()
                    .unwrap();
                let expected = hrdr_app::reload_invalid_message(&expected);
                h.app.config_mtime = None;
                if manual {
                    h.submit("/reload").await;
                } else {
                    h.app.maybe_reload_config();
                }
                assert_eq!(h.app.toasts.last_body(), Some(expected.as_str()), "{text}");
                assert_eq!(h.app.cfg.unix_style_paths, active);
                assert_eq!(h.app.dir, dir);
                assert_eq!(h.app.bell, bell);
                assert_eq!(
                    h.app.config_mtime,
                    Some(std::fs::metadata(&path).unwrap().modified().unwrap())
                );
                let diagnostic = if text.contains("sandbox_writable_roots") {
                    let label =
                        hrdr_tools::display_path(std::path::Path::new(r"relative\root"), active);
                    format!("sandbox_writable_roots entries must be absolute paths: {label:?}")
                } else {
                    format!(
                        "{}: could not parse config file:",
                        hrdr_tools::display_path(&path, active)
                    )
                };
                assert!(expected.contains(&diagnostic), "{expected}");
            }
        }
        std::fs::write(&path, format!("unix_style_paths = {}\n", !active)).unwrap();
        h.app.config_mtime = None;
        h.app.maybe_reload_config();
        assert_eq!(h.app.cfg.unix_style_paths, !active);
        assert_eq!(
            h.app.config_mtime,
            Some(std::fs::metadata(&path).unwrap().modified().unwrap())
        );
    }
}

#[tokio::test]
async fn config_mutation_path_style_tui_forwarding_and_mtime() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let path = hrdr_agent::config_file_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    for style in [true, false] {
        h.app.cfg.unix_style_paths = style;
        h.app.config_mtime = None;
        h.app.config_len = None;
        std::fs::write(&path, b"\xffinvalid UTF-8").unwrap();
        let label = hrdr_tools::display_path(&path, style);
        h.app
            .persist_setting("theme", hrdr_agent::ConfigValue::Str(r"C:\value\unchanged"));
        assert_eq!(
            h.app.toasts.last_body(),
            Some(format!("couldn't save 'theme' to config: reading config file {label}").as_str())
        );
        assert_eq!(h.app.config_mtime, None);
        assert_eq!(h.app.config_len, None);
        h.app.unpersist_setting("theme");
        assert_eq!(
            h.app.toasts.last_body(),
            Some(format!("couldn't update config: reading config file {label}").as_str())
        );
        assert_eq!(h.app.config_mtime, None);
        assert_eq!(h.app.config_len, None);
        assert_eq!(std::fs::read(&path).unwrap(), b"\xffinvalid UTF-8");

        std::fs::write(&path, "# preserved\n").unwrap();
        h.app
            .persist_setting("theme", hrdr_agent::ConfigValue::Str(r"C:\value\unchanged"));
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(h.app.config_mtime, Some(meta.modified().unwrap()));
        assert_eq!(h.app.config_len, Some(meta.len()));
        h.app.toasts = hjkl_holler::HollerBus::new();
        h.app.maybe_reload_config();
        assert_eq!(h.app.toasts.last_body(), None);
        let doc = hrdr_agent::read_config_file::<serde_json::Value>().unwrap();
        assert_eq!(doc["theme"].as_str(), Some(r"C:\value\unchanged"));
        h.app.config_mtime = None;
        h.app.config_len = None;
        h.app.unpersist_setting("theme");
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(h.app.config_mtime, Some(meta.modified().unwrap()));
        assert_eq!(h.app.config_len, Some(meta.len()));
        h.app.toasts = hjkl_holler::HollerBus::new();
        h.app.maybe_reload_config();
        assert_eq!(h.app.toasts.last_body(), None);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# preserved\n");
    }
}

#[tokio::test]
async fn session_read_diagnostics_restyle_on_reload_without_rewriting_files() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let cwd = h.app.current_cwd();
    let broken = hrdr_app::session_file_path(&cwd, "broken");
    std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
    let json = r#"{"version":"C:\\reason\\unchanged"}"#;
    std::fs::write(&broken, json).unwrap();
    let reason = serde_json::from_str::<hrdr_app::Session>(json)
        .unwrap_err()
        .to_string();
    let mtime = std::fs::metadata(&broken).unwrap().modified().unwrap();
    // Only this test's cwd directory is ours: see `isolated_data_home`.
    let sessions = hrdr_app::list_sessions(true)
        .into_iter()
        .filter(|meta| meta.path.parent() == broken.parent())
        .collect();
    h.app.session_selector = Some(crate::app::session_selector(sessions));
    h.app.session_selector.as_mut().unwrap().push_char('b');
    h.render();
    for style in [false, true] {
        hrdr_agent::persist_setting(
            "unix_style_paths",
            hrdr_agent::ConfigValue::Bool(style),
            false,
        )
        .unwrap();
        h.app.apply_config_reload(true);
        let expected_path = hrdr_tools::display_path(&broken, style);
        let expected = format!("parsing {expected_path}: {reason}");
        let sel = h.app.session_selector.as_ref().unwrap();
        assert_eq!(sel.filter, "b");
        assert_eq!(sel.selected, 0);
        let meta = sel.current().unwrap();
        assert_eq!(meta.path, broken);
        assert_eq!(meta.id, "broken");
        assert_eq!(meta.error.as_deref(), Some(expected.as_str()));
        h.render();
        assert_eq!(
            h.app.session_rows.as_ref().unwrap().rows[0].4.as_deref(),
            Some(expected.as_str())
        );
        h.app.resume_locked_path("broken".into(), &broken);
        assert_eq!(
            h.app.toasts.last_body(),
            Some(format!("can't load session broken: parsing {expected_path}").as_str())
        );
        h.app.fork_session("broken".into(), &broken);
        assert_eq!(
            h.app.toasts.last_body(),
            Some(
                format!("couldn't fork session broken: reading {expected_path}: {expected}")
                    .as_str()
            )
        );
        assert_eq!(h.app.current_cwd(), cwd);
        assert!(h.app.state().id.is_none());
        assert_eq!(std::fs::read_to_string(&broken).unwrap(), json);
        assert_eq!(
            std::fs::metadata(&broken).unwrap().modified().unwrap(),
            mtime
        );
    }
}

#[tokio::test]
async fn session_style_reload_repairs_metadata_and_preserves_picker_snapshot() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let broken = h._tmp.path().join("broken.json");
    std::fs::write(&broken, "{{{").unwrap();
    let meta = |id: &str| hrdr_app::SessionMeta {
        id: id.into(),
        name: id.into(),
        cwd: String::new(),
        updated: 0,
        path: h._tmp.path().join(format!("{id}.json")),
        error: None,
    };
    let mut corrupt = meta("broken");
    corrupt.name.clear();
    corrupt.error = Some(format!(
        "{:#}",
        hrdr_app::Session::load_path(&broken, true).unwrap_err()
    ));
    let choices = vec![corrupt, meta("match-a"), meta("match-b"), meta("hidden")];
    let paths: Vec<_> = choices.iter().map(|m| m.path.clone()).collect();
    h.app.session_selector = Some(crate::app::session_selector(choices));
    let sel = h.app.session_selector.as_mut().unwrap();
    for c in "match".chars() {
        sel.push_char(c);
    }
    sel.down();
    assert_eq!(sel.selected, 1);
    assert_eq!(sel.current().unwrap().path, paths[2]);
    h.render();

    let mut repaired = hrdr_app::Session::new(hrdr_app::SessionState {
        name: "match repaired".into(),
        cwd: h
            ._tmp
            .path()
            .join("searchable-workspace")
            .to_string_lossy()
            .into_owned(),
        ..Default::default()
    });
    repaired.updated = 1_700_000_000;
    std::fs::write(&broken, serde_json::to_vec(&repaired).unwrap()).unwrap();
    for style in [false, true] {
        hrdr_agent::persist_setting(
            "unix_style_paths",
            hrdr_agent::ConfigValue::Bool(style),
            false,
        )
        .unwrap();
        h.app.apply_config_reload(true);
        let sel = h.app.session_selector.as_ref().unwrap();
        assert_eq!(sel.filter, "match");
        assert_eq!(sel.current().unwrap().path, paths[2]);
        let fixed = sel
            .rows()
            .find(|m| m.path == broken)
            .expect("repaired name searchable");
        assert_eq!(fixed.id, "broken");
        assert_eq!(fixed.name, repaired.state.name);
        assert_eq!(fixed.cwd, repaired.state.cwd);
        assert_eq!(fixed.updated, repaired.updated);
        assert_eq!(fixed.error, None);
        h.render();
        let row = &h.app.session_rows.as_ref().unwrap().rows[0];
        assert_eq!(row.0, "broken");
        assert_eq!(row.1, repaired.state.name);
        assert_eq!(row.4, None);
    }
    let sel = h.app.session_selector.as_mut().unwrap();
    while !sel.filter.is_empty() {
        sel.backspace();
    }
    assert_eq!(
        sel.rows().map(|m| m.path.clone()).collect::<Vec<_>>(),
        paths
    );
    for c in "searchable-workspace".chars() {
        sel.push_char(c);
    }
    assert_eq!(sel.rows().count(), 1);
    assert_eq!(sel.current().unwrap().path, broken);
    for c in "no-such-session".chars() {
        sel.push_char(c);
    }
    assert!(sel.current().is_none());
    let empty_filter = sel.filter.clone();
    h.render();
    hrdr_agent::persist_setting(
        "unix_style_paths",
        hrdr_agent::ConfigValue::Bool(false),
        false,
    )
    .unwrap();
    h.app.apply_config_reload(true);
    let sel = h.app.session_selector.as_mut().unwrap();
    assert_eq!(sel.filter, empty_filter);
    assert!(sel.current().is_none());
    assert_eq!(sel.selected, 0);
    while !sel.filter.is_empty() {
        sel.backspace();
    }
    assert_eq!(
        sel.rows().map(|m| m.path.clone()).collect::<Vec<_>>(),
        paths
    );
}

#[tokio::test]
async fn path_style_reload_updates_cwd_chrome_and_warm_session_picker() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let initial_cwd = h.app.current_cwd();
    let initial_expected = if cfg!(windows) {
        initial_cwd.replace('\\', "/")
    } else {
        initial_cwd.clone()
    };
    assert_eq!(h.app.dir, initial_expected);
    let cwd = h._tmp.path().join("nested");
    std::fs::create_dir(&cwd).unwrap();
    h.app.apply_cwd(cwd.clone());
    let raw_cwd = cwd.to_string_lossy().into_owned();
    assert_eq!(
        h.app.dir,
        if cfg!(windows) {
            raw_cwd.replace('\\', "/")
        } else {
            raw_cwd.clone()
        }
    );
    let slug = hrdr_agent::cwd_slug(&raw_cwd);
    let session_path = h._tmp.path().join("session.json");
    h.app.session_selector = Some(crate::app::session_selector(vec![hrdr_app::SessionMeta {
        id: "path-style".into(),
        name: "Path style".into(),
        cwd: raw_cwd.clone(),
        updated: jiff::Timestamp::now().as_second() as u64,
        path: session_path.clone(),
        error: None,
    }]));
    h.render();
    let width = h.app.session_rows.as_ref().unwrap().inner_w;
    for style in [false, true] {
        hrdr_agent::persist_setting(
            "unix_style_paths",
            hrdr_agent::ConfigValue::Bool(style),
            false,
        )
        .unwrap();
        let agent = h.app.agent.clone();
        let guard = agent.lock().await;
        h.app.apply_config_reload(true);
        let expected = if cfg!(windows) && style {
            raw_cwd.replace('\\', "/")
        } else {
            raw_cwd.clone()
        };
        assert_eq!(
            h.app.dir, expected,
            "chrome updates before the agent unlocks"
        );
        h.render();
        let cache = h.app.session_rows.as_ref().unwrap();
        assert_eq!(cache.inner_w, width);
        assert_eq!(cache.filter, "");
        assert_eq!(cache.rows[0].3, expected);
        let meta = h
            .app
            .session_selector
            .as_ref()
            .unwrap()
            .rows()
            .next()
            .unwrap();
        assert_eq!(meta.cwd, raw_cwd);
        assert_eq!(meta.id, "path-style");
        assert_eq!(meta.path, session_path);
        assert_eq!(guard.cwd(), cwd);
        drop(guard);
        assert_eq!(h.app.current_cwd(), raw_cwd);
        assert_eq!(hrdr_agent::cwd_slug(&h.app.current_cwd()), slug);
        let selector = h.app.session_selector.take();
        // The header's fixed overhead sits well under the default width, so a
        // width of the default plus the path's display width always fits the
        // cwd row on one row, however long the temp directory is.
        let width = u16::try_from(
            usize::from(Harness::DEFAULT_WIDTH)
                + unicode_width::UnicodeWidthStr::width(expected.as_str()),
        )
        .expect("test terminal width");
        let screen = h.render_w(width);
        assert!(screen.contains(&expected), "{screen}");
        h.app.session_selector = selector;
    }
}

#[tokio::test]
async fn path_style_reload_reaches_following_tool_results() {
    let _home = isolated_data_home();
    let replies = [false, true]
        .into_iter()
        .flat_map(|_| {
            [
                MockReply::ToolCall {
                    name: "read".into(),
                    args: r#"{"path":"nested/missing"}"#.into(),
                },
                MockReply::Text("done".into()),
            ]
        })
        .collect();
    let mut h = Harness::new(replies).await;
    for style in [false, true] {
        hrdr_agent::persist_setting(
            "unix_style_paths",
            hrdr_agent::ConfigValue::Bool(style),
            false,
        )
        .unwrap();
        let agent = h.app.agent.clone();
        let guard = agent.lock().await;
        h.app.apply_config_reload(true);
        tokio::task::yield_now().await;
        drop(guard);
        assert_eq!(agent.lock().await.unix_style_paths(), style);
        h.submit("read the missing file").await;
        let result = h
            .app
            .transcript()
            .iter()
            .rev()
            .find_map(|entry| match &entry.kind {
                EntryKind::Tool {
                    name,
                    result,
                    done: true,
                    ..
                } if name == "read" => Some(result),
                _ => None,
            })
            .expect("the real read tool completed");
        let suffix = if cfg!(windows) && !style {
            r"nested\missing"
        } else {
            "nested/missing"
        };
        assert!(result.contains(suffix), "{result}");
    }
}

#[tokio::test]
async fn path_style_reload_rebuilds_warm_tool_headers_without_changing_payloads() {
    let _home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.verbose = true;
    h.app.cfg.unix_style_paths = true;
    let args = r#"{"path":"docs/backlog.md","old_string":"a\\b/c","new_string":"x\\y/z"}"#;
    let result = "@@ -1 +1 @@\n-a\\b/c\n+x\\y/z";
    let idx = h.app.transcript().len();
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "path-style".into(),
        name: "edit".into(),
        args: args.into(),
        result: result.into(),
        ok: true,
        done: true,
    }));
    assert!(h.render().contains("edit docs/backlog.md"));
    let warm = crate::ui::block_cache_ptr(h.app.render_cache_id, idx);
    assert!(warm.is_some());
    h.render();
    assert_eq!(crate::ui::block_cache_ptr(h.app.render_cache_id, idx), warm);
    for style in [false, true] {
        hrdr_agent::persist_setting(
            "unix_style_paths",
            hrdr_agent::ConfigValue::Bool(style),
            false,
        )
        .unwrap();
        h.app.apply_config_reload(true);
        assert_eq!(h.app.cfg.unix_style_paths, style);
        assert!(crate::ui::block_cache_ptr(h.app.render_cache_id, idx).is_none());
        let screen = h.render();
        let expected = if cfg!(windows) && !style {
            r"edit docs\backlog.md"
        } else {
            "edit docs/backlog.md"
        };
        assert!(screen.contains(expected), "{screen}");
        assert!(crate::ui::block_cache_ptr(h.app.render_cache_id, idx).is_some());
        let EntryKind::Tool {
            args: actual_args,
            result: actual_result,
            ..
        } = &h.app.transcript()[idx].kind
        else {
            panic!("tool disappeared")
        };
        assert_eq!(actual_args, args);
        assert_eq!(actual_result, result);
    }
}

/// A `/theme` switch invalidates every cached block and the next render
/// rebuilds them with the new theme's colors — the bug that made old colors
/// persist in cached rows.
#[tokio::test]
async fn a_theme_switch_invalidates_transcript_cache() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.push_entry(Entry::user("hello"));
    h.app.push_entry(Entry::assistant("hi there"));

    // First render populates the block cache. Indices 2=user, 3=assistant
    // (0=header, 1=notice are the initial entries; the header is never cached).
    h.render();
    let before: Vec<Option<usize>> = (2..=3)
        .map(|idx| crate::ui::block_cache_ptr(h.app.render_cache_id, idx))
        .collect();
    assert!(
        before.iter().all(Option::is_some),
        "every entry should be cached after one render"
    );

    // Change theme via `/theme <name>` — goes through TuiHost::set_theme,
    // which now calls clear_transcript_cache().
    h.app.submit_input("/theme catppuccin-mocha".to_string());

    // Cache is now empty — old pointers should be gone.
    let after_cmd: Vec<Option<usize>> = (2..=3)
        .map(|idx| crate::ui::block_cache_ptr(h.app.render_cache_id, idx))
        .collect();
    assert!(
        after_cmd.iter().all(Option::is_none),
        "theme switch must clear the render cache: {after_cmd:?}"
    );

    // Re-render builds rows with the new theme.
    h.render();
    let after_render: Vec<Option<usize>> = (2..=3)
        .map(|idx| crate::ui::block_cache_ptr(h.app.render_cache_id, idx))
        .collect();
    assert!(
        after_render.iter().all(Option::is_some),
        "re-render after theme switch must repopulate the cache"
    );

    // Verify the rendered output actually shows the new theme's colors.
    let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let theme = &h.app.theme;
    let row_text = |y: u16| -> String {
        (0..59)
            .filter_map(|x| buf.cell(Position::new(x, y)).map(|c| c.symbol()))
            .collect()
    };
    let reply_y = (0..20)
        .find(|&y| row_text(y).contains("hi there"))
        .expect("assistant text visible after theme switch");
    // The assistant block has no background (Reset), but its text foreground
    // must be the new theme's assistant color.
    let cell = buf.cell(Position::new(2, reply_y)).unwrap();
    assert_eq!(
        cell.fg, theme.assistant,
        "assistant text should wear the new theme's assistant color after re-render"
    );
}

/// A command handed to hrdr on the command line does exactly what typing it does.
///
/// `hrdr /new`, `hrdr /model`, `hrdr '!git status'`, `hrdr ':command …'` — all of it
/// goes through `submit_input`, the same function `Enter` calls, so the two can't
/// drift: a command the input box learns, the command line gets for free. What is
/// checked here is that each *kind* of input is still told apart when it arrives
/// this way — a slash command runs locally instead of being sent to the model, a
/// plain message starts a turn.
#[tokio::test]
async fn a_command_line_command_runs_the_same_path_as_typing_it() {
    // A slash command runs locally: it does its work in the session, and nothing
    // is sent to the model.
    let mut h = Harness::new(vec![]).await;
    h.app.submit_input("/help".to_string());
    let printed = h
        .app
        .popup
        .as_ref()
        .map(|p| p.text.clone())
        .expect("the /help popup");
    assert!(
        printed.contains("/model"),
        "`hrdr /help` should print the command list, as typing it does: {printed}"
    );
    assert!(!h.app.running(), "a slash command must not start a turn");

    // A plain message opens the session with a turn to the model.
    let mut h = Harness::new(vec![MockReply::Text("on it".to_string())]).await;
    h.app.submit_input("fix the failing test".to_string());
    h.pump().await;
    let out = h.render();
    assert!(out.contains("fix the failing test"), "the message is shown");
    assert!(out.contains("on it"), "and the model answered it: {out}");

    // The input box is left empty either way — the command was consumed, not
    // dropped into the draft for the user to press Enter on themselves.
    assert_eq!(h.app.editor.content(), "");
}

/// The `/model` selector renders both columns (friendly model · provider),
/// narrows as you type into its fuzzy filter, and closes on Esc.
#[tokio::test]
async fn model_selector_renders_columns_filters_and_closes() {
    let mut h = Harness::new(vec![]).await;
    let choices = vec![
        hrdr_agent::ModelChoice {
            provider: "zen".into(),
            model: "claude-fable-5".into(),
            provider_label: "OpenCode Zen".into(),
            model_label: "Claude Fable 5.0".into(),
            context_window: None,
        },
        hrdr_agent::ModelChoice {
            provider: "go".into(),
            model: "deepseek-v4-pro".into(),
            provider_label: "OpenCode Go".into(),
            model_label: "DeepSeek V4 Pro".into(),
            context_window: None,
        },
    ];
    h.app.model_selector = Some(crate::app::model_selector(choices));

    let screen = h.render();
    assert!(screen.contains("Search"), "search line missing: {screen}");
    assert!(
        screen.contains("Claude Fable 5.0"),
        "model column: {screen}"
    );
    assert!(screen.contains("OpenCode Zen"), "provider column: {screen}");
    assert!(screen.contains("DeepSeek V4 Pro"), "second row: {screen}");

    // Typing filters to just the DeepSeek row (matches the model name).
    h.type_str("deepseek");
    let screen = h.render();
    assert!(
        screen.contains("DeepSeek V4 Pro"),
        "kept the match: {screen}"
    );
    assert!(
        !screen.contains("Claude Fable 5.0"),
        "filtered the non-match out: {screen}"
    );
    // Model left, provider right: on the row, the model precedes the provider.
    let row = screen
        .lines()
        .find(|l| l.contains("DeepSeek V4 Pro"))
        .expect("the DeepSeek row");
    let model_at = row.find("DeepSeek V4 Pro").expect("model on the row");
    let prov_at = row.find("OpenCode Go").expect("provider on the row");
    assert!(model_at < prov_at, "model is left of the provider: {row:?}");

    // Esc closes the modal.
    h.press(KeyCode::Esc);
    assert!(h.app.model_selector.is_none(), "Esc closes the selector");
    assert!(!h.render().contains("Search"), "modal is gone after Esc");
}

/// A harness launched on `local://refused-model`, plus the recovery `main` would
/// hand the TUI for it — no frontend call made yet, so a test can drive the
/// production wiring itself.
async fn refused_startup_harness() -> (Harness, crate::RefusedDefault) {
    let h = Harness::build_with(
        vec![MockReply::Text("on it".to_string())],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |config| {
            // The launch settled on an identity this endpoint does not serve — the
            // situation a refusal reports.
            config.model = "local://refused-model".parse().unwrap();
            // …and `local` is defined as a provider TABLE pointing at the mock: a
            // `/model` switch re-resolves the endpoint from the provider, so this is
            // what lets the test watch the picked model actually land and answer.
            config.providers.insert(
                "local".to_string(),
                hrdr_agent::ProviderConfig {
                    base_url: config.base_url.clone(),
                    model: Some("test-model".to_string()),
                    ..Default::default()
                },
            );
        },
    )
    .await;
    let denied = hrdr_agent::NotEntitled {
        provider: "local".to_string(),
        model: "refused-model".to_string(),
        entitled: vec!["test-model".to_string()],
    };
    let Some(hrdr_app::Recovery::Ask { refused, notice }) =
        hrdr_app::recover_refused(&denied, true, false)
    else {
        panic!("an interactive refusal is a question");
    };
    assert_eq!(refused.to_string(), "local://refused-model");
    (h, crate::RefusedDefault { refused, notice })
}

/// A launch that settles on a refused identity, up to the seam `main` hands the
/// TUI: the same [`hrdr_app::recover_refused`] call decides the notice and the
/// identity, and `apply_refused_default` is what `hrdr_tui::run` calls with it.
///
/// Returns the harness (launched on `local://refused-model`) and the notice now in
/// its transcript.
async fn refused_startup_picker() -> (Harness, String) {
    let (mut h, refused) = refused_startup_harness().await;
    let notice = refused.notice.clone();
    crate::apply_refused_default(&mut h.app, Some(refused));
    assert!(
        h.app.model_selector.is_some(),
        "the picker is open so the user can choose"
    );
    (h, notice)
}

/// A refused startup default still starts the TUI: the transcript says why — in a
/// persistent line, not a toast — and the model picker opens on the refused
/// identity's provider. Nothing is substituted: the session stays where it was
/// and the config is untouched until the user answers.
#[tokio::test]
async fn a_refused_startup_default_shows_the_reason_and_opens_the_picker() {
    let (mut h, notice) = refused_startup_picker().await;

    assert!(
        h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Notice(s) if s == &notice)),
        "the reason is a persistent startup line, not a transient toast:\n{:?}",
        h.app.transcript()
    );
    assert!(
        notice.contains("local://refused-model"),
        "the identity that failed is named: {notice}"
    );
    let selector = h
        .app
        .model_selector
        .as_ref()
        .expect("the picker opens so the user can choose");
    assert!(selector.rows().count() > 0, "the picker is not empty");
    assert!(
        selector.rows().all(|c| c.provider == "local"),
        "restricted to the refused provider's usable models: {:?}",
        selector.rows().collect::<Vec<_>>()
    );
    assert!(
        h.render().contains("Search"),
        "the picker is on screen: {}",
        h.render()
    );

    // The refusal is a question, not a switch: the session is still on the
    // identity it launched on, and no choice was written to the config.
    assert_eq!(h.app.state().model.to_string(), "local://refused-model");
    assert_eq!(h.app.cfg.model.to_string(), "local://refused-model");
    assert_eq!(h._mock.request_count(), 0, "nothing was sent");
}

/// The model-mismatch guard: a refusal names the model LAUNCH settled on, and a
/// session running a different model must act on none of it. The harness does not
/// auto-resume (`auto_resume: false`), so this covers exactly that guard — not a
/// resumed session replacing the identity.
#[tokio::test]
async fn a_refusal_of_another_model_than_the_session_runs_is_silent() {
    let mut h = Harness::new(vec![]).await;
    assert_eq!(
        h.app.state().model.to_string(),
        "local://test-model",
        "the premise: the session runs a different model from the refusal's (no resume here)"
    );
    let denied = hrdr_agent::NotEntitled {
        provider: "local".to_string(),
        model: "refused-model".to_string(),
        entitled: vec!["test-model".to_string()],
    };
    let Some(hrdr_app::Recovery::Ask { refused, notice }) =
        hrdr_app::recover_refused(&denied, true, false)
    else {
        panic!("an interactive refusal is a question");
    };
    h.app.recover_refused_default(crate::RefusedDefault {
        refused,
        notice: notice.clone(),
    });

    assert!(
        h.app.model_selector.is_none(),
        "no picker for a model the session is not on"
    );
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Notice(s) if s == &notice)),
        "and nothing is said about it either"
    );
}

/// The bug this item exists for: `hrdr "fix the bug"` used to submit the message
/// before the first frame, so the turn went out on the identity the account had
/// just refused — while the picker meant to replace it was on screen. The line
/// waits for the pick.
#[tokio::test]
async fn a_launch_message_is_not_sent_while_the_refused_default_picker_is_open() {
    let (mut h, _) = refused_startup_picker().await;

    assert!(matches!(
        h.app.submit_startup_input("fix the bug".to_string()),
        Action::None
    ));
    h.pump().await;

    assert!(!h.app.running(), "no turn starts while the picker is open");
    assert_eq!(h._mock.request_count(), 0, "nothing reached the model");
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t.contains("fix the bug"))),
        "the message is not in the conversation: {:?}",
        h.app.transcript()
    );
    assert!(
        h.app.model_selector.is_some(),
        "the picker still owns the screen"
    );
}

/// A launch COMMAND is not a prompt: `/new`, `!cmd` still do their work
/// immediately, picker or not — only a message waits for a model to send it to.
#[tokio::test]
async fn a_launch_command_still_runs_while_the_refused_default_picker_is_open() {
    let (mut h, _) = refused_startup_picker().await;

    // `/help` takes the local slash path: it prints its popup now.
    assert!(matches!(
        h.app.submit_startup_input("/help".to_string()),
        Action::None
    ));
    assert!(
        h.app.held_startup_input.is_none(),
        "a command is not held for a model pick"
    );
    let printed = h
        .app
        .popup
        .as_ref()
        .map(|p| p.text.clone())
        .expect("the /help popup: the command ran");
    assert!(printed.contains("/model"), "{printed}");
    assert!(!h.app.running(), "a slash command starts no turn");

    // `!cmd` takes the local shell-escape path: the shell starts now, and no
    // model turn is spawned for it.
    if !no_user_shell() {
        assert!(matches!(
            h.app.submit_startup_input("!echo launch-shell".to_string()),
            Action::None
        ));
        assert!(
            h.app.held_startup_input.is_none(),
            "a shell escape is not held for a model pick"
        );
        assert!(
            h.app.user_shell.is_some(),
            "the !cmd path started the user's shell"
        );
        assert_eq!(h._mock.request_count(), 0, "and no model turn was started");
    }
}

/// …and it is sent once the pick has landed — not on the keystroke, and not
/// before the switch is applied.
#[tokio::test]
async fn a_launch_message_is_sent_once_the_model_pick_lands() {
    let (mut h, _) = refused_startup_picker().await;
    h.app.submit_startup_input("fix the bug".to_string());

    let picked = {
        let selector = h.app.model_selector.as_ref().expect("the picker is open");
        match selector.current() {
            Some(choice) => choice.clone(),
            None => panic!("the picker has a row to pick"),
        }
    };
    assert_ne!(
        format!("{}://{}", picked.provider, picked.model),
        "local://refused-model",
        "the pick is a different identity from the one refused"
    );

    h.press(KeyCode::Enter);
    h.wait_for("the model switch", |msg| {
        matches!(msg, TurnMsg::SwitchComplete(..))
    })
    .await;
    h.pump().await;

    let screen = h.render();
    assert!(
        screen.contains("fix the bug"),
        "the held message went out after the pick: {screen}"
    );
    assert!(
        screen.contains("on it"),
        "and the model answered it: {screen}"
    );
    assert_eq!(
        h.app.state().model.to_string(),
        format!("{}://{}", picked.provider, picked.model),
        "on the model the user picked"
    );
    assert_eq!(
        h.app.cfg.model.to_string(),
        "local://refused-model",
        "and the config is untouched — Enter is a switch for this session only"
    );
}

/// A `:name` prompt command is a MESSAGE, not a local command: `:review` expands
/// into a normal prompt (in `hrdr_app::prepare_outgoing_tracked`), so with the
/// refused-default picker open it waits for the pick like any other launch
/// message — and is never sent on the identity the account just refused.
#[tokio::test]
async fn a_launch_prompt_command_is_held_like_any_other_message() {
    let (mut h, _) = refused_startup_picker().await;

    assert!(matches!(
        h.app.submit_startup_input(":review src/lib.rs".to_string()),
        Action::None
    ));
    h.pump().await;

    assert_eq!(
        h.app.held_startup_input.as_deref(),
        Some(":review src/lib.rs"),
        "the prompt command is held, not run"
    );
    assert!(!h.app.running(), "no turn starts while the picker is open");
    assert_eq!(h._mock.request_count(), 0, "nothing reached the model");
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t.contains(":review"))),
        "the line is not in the conversation: {:?}",
        h.app.transcript()
    );

    // The switch releases it: only now does it become the model turn it always was.
    h.press(KeyCode::Enter);
    h.wait_for("the model switch", |msg| {
        matches!(msg, TurnMsg::SwitchComplete(..))
    })
    .await;
    h.pump().await;

    assert!(
        h.app.held_startup_input.is_none(),
        "the pick released the held line"
    );
    let screen = h.render();
    assert!(
        screen.contains(":review src/lib.rs"),
        "the held line went out after the pick: {screen}"
    );
    assert!(
        screen.contains("on it"),
        "and the model answered it: {screen}"
    );
    assert!(
        h._mock.request_count() > 0,
        "the turn ran on the picked identity"
    );
}

/// A path-like `/` line is not an attempted slash command (`/etc/hosts` is not a
/// command name), so it becomes a model turn — and therefore waits behind the
/// refused-default picker instead of being sent on the refused identity.
#[tokio::test]
async fn a_launch_path_like_slash_line_is_held() {
    let (mut h, _) = refused_startup_picker().await;

    assert!(matches!(
        h.app
            .submit_startup_input("/etc/hosts looks wrong".to_string()),
        Action::None
    ));
    h.pump().await;

    assert_eq!(
        h.app.held_startup_input.as_deref(),
        Some("/etc/hosts looks wrong"),
        "the message is held, not routed as a command"
    );
    assert!(!h.app.running(), "no turn starts while the picker is open");
    assert_eq!(h._mock.request_count(), 0, "nothing reached the model");
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t.contains("/etc/hosts"))),
        "the line is not in the conversation: {:?}",
        h.app.transcript()
    );

    // The switch releases it: only now does it become a model turn.
    h.press(KeyCode::Enter);
    h.wait_for("the model switch", |msg| {
        matches!(msg, TurnMsg::SwitchComplete(..))
    })
    .await;
    h.pump().await;

    assert!(
        h.app.held_startup_input.is_none(),
        "the pick released the held line"
    );
    let screen = h.render();
    assert!(
        screen.contains("/etc/hosts looks wrong"),
        "the held line went out after the pick: {screen}"
    );
    assert!(
        screen.contains("on it"),
        "and the model answered it: {screen}"
    );
    assert!(
        h._mock.request_count() > 0,
        "the turn ran on the picked identity"
    );
}

/// The production wiring `main` → TUI: `apply_refused_default` with a recovery
/// shows the reason and opens the picker; `None` (an ordinary launch) changes
/// nothing.
#[tokio::test]
async fn apply_refused_default_answers_only_a_refusal() {
    let (mut h, refused) = refused_startup_harness().await;
    crate::apply_refused_default(&mut h.app, Some(refused.clone()));

    assert!(
        h.app.model_selector.is_some(),
        "the picker opens on the refused provider"
    );
    assert!(
        h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Notice(s) if s == &refused.notice)),
        "the reason is a persistent startup line: {:?}",
        h.app.transcript()
    );

    let mut h = Harness::new(vec![]).await;
    let before = h.app.transcript().len();
    crate::apply_refused_default(&mut h.app, None);
    assert!(h.app.model_selector.is_none(), "no picker for `None`");
    assert_eq!(
        h.app.transcript().len(),
        before,
        "and nothing is said for `None`"
    );
}

/// The production wiring `run_loop` uses: the launch line goes through
/// `submit_startup_input`, so a message waits behind the refused-default picker
/// while a local command still runs immediately.
#[tokio::test]
async fn dispatch_launch_command_routes_through_the_startup_hold() {
    let (mut h, _) = refused_startup_picker().await;

    assert!(matches!(
        crate::tui::dispatch_launch_command(&mut h.app, Some("hello".to_string())),
        Action::None
    ));
    assert_eq!(
        h.app.held_startup_input.as_deref(),
        Some("hello"),
        "a message is held behind the picker"
    );
    assert!(
        !h.app.running(),
        "and no turn starts on the refused identity"
    );

    assert!(matches!(
        crate::tui::dispatch_launch_command(&mut h.app, Some("/help".to_string())),
        Action::None
    ));
    assert!(
        h.app.popup.is_some(),
        "`/help` still runs immediately, picker or not"
    );
}

/// Restoring a held launch line must not wipe what the user has typed since: the
/// held line goes ABOVE it, as one undoable edit.
#[tokio::test]
async fn restoring_a_held_line_keeps_what_the_user_typed() {
    let mut h = Harness::new(vec![]).await;
    h.app.held_startup_input = Some("fix the bug".to_string());
    h.app.editor.set_content("second thoughts");

    h.app.restore_held_startup_input();

    assert_eq!(
        h.app.editor.content(),
        "fix the bug\nsecond thoughts",
        "the held line sits above the text the user typed"
    );
    assert!(h.app.held_startup_input.is_none());

    // An empty composer still just takes the held line (no stray blank line).
    h.app.held_startup_input = Some("fix the bug".to_string());
    h.app.editor.set_content("");
    h.app.restore_held_startup_input();
    assert_eq!(h.app.editor.content(), "fix the bug");
}

/// A full event queue must DELAY `SwitchComplete`, never drop it: it is the only
/// thing that releases a held launch message, so a lost completion strands the
/// user's words behind a switch that already landed.
#[tokio::test]
async fn a_full_event_queue_delays_the_switch_completion_instead_of_losing_it() {
    use hrdr_app::CommandHost;

    let mut h = Harness::new(vec![]).await;
    let poster = {
        super::commands::TuiHost {
            app: &mut h.app,
            from_hub: false,
            hub_error: None,
        }
        .switch_completion_poster()
    };

    // Fill the queue to capacity: the fast path cannot take the completion now.
    for _ in 0..super::TUI_EVENT_CAP {
        h.app
            .tx
            .try_send(TurnMsg::PeerReady)
            .expect("room while filling the queue");
    }
    poster(hrdr_app::SwitchCompletion::default());
    drop(poster);

    // The fallback task sends as soon as there is room, so draining reveals it.
    let mut delivered = false;
    for _ in 0..=super::TUI_EVENT_CAP {
        let msg = h.rx.recv().await.expect("the queue stays open");
        if matches!(msg, TurnMsg::SwitchComplete(..)) {
            delivered = true;
            break;
        }
    }
    assert!(
        delivered,
        "the completion was delivered once the queue drained, not dropped"
    );
}

/// Cancelling the picker never drops the user's words and never sends them: they
/// go back into the input box, where the next Enter is the user's own decision.
#[tokio::test]
async fn a_launch_message_returns_to_the_composer_when_the_picker_is_cancelled() {
    let (mut h, _) = refused_startup_picker().await;
    h.app.submit_startup_input("fix the bug".to_string());

    h.press(KeyCode::Esc);

    assert!(h.app.model_selector.is_none(), "Esc closes the picker");
    assert_eq!(
        h.app.editor.content(),
        "fix the bug",
        "the message is back in the composer"
    );
    assert!(!h.app.running());
    assert_eq!(h._mock.request_count(), 0, "and was never sent");
}

/// A pick that cannot be applied starts no switch, so nothing will ever release a
/// held launch message — it goes back to the composer, never out on the identity
/// that was refused.
#[tokio::test]
async fn a_launch_message_returns_to_the_composer_when_the_pick_cannot_be_applied() {
    let (mut h, _) = refused_startup_picker().await;
    // Stand in for a picker row that does not resolve — `apply_choice` rejects the
    // provider before any switch task (and its completion) exists.
    h.app.model_selector = Some(crate::app::model_selector(vec![hrdr_agent::ModelChoice {
        provider: "no-such-provider".into(),
        model: "m".into(),
        provider_label: "No Such Provider".into(),
        model_label: "m".into(),
        context_window: None,
    }]));
    h.app.submit_startup_input("fix the bug".to_string());

    h.press(KeyCode::Enter);
    h.pump().await;

    assert_eq!(
        h.app.editor.content(),
        "fix the bug",
        "the message waits in the composer, unsent"
    );
    assert!(!h.app.running(), "and no turn started");
    assert_eq!(h._mock.request_count(), 0);
}

/// The `/resume` session picker mirrors the `/model` selector: columns
/// (id · name · age · cwd), fuzzy filter across all three text columns, and
/// Esc to close.
#[tokio::test]
async fn session_selector_renders_columns_filters_and_closes() {
    let mut h = Harness::new(vec![]).await;
    // A recent timestamp so the age cell reads "2m ago" (epoch 0 would render
    // a "20644d…" age too wide for the column and get truncated).
    let two_min_ago = (jiff::Timestamp::now().as_second() - 120) as u64;
    let meta = |id: &str, name: &str, cwd: &str| hrdr_app::SessionMeta {
        id: id.to_string(),
        name: name.to_string(),
        cwd: cwd.to_string(),
        updated: two_min_ago,
        path: std::path::PathBuf::from(format!("/tmp/{id}.json")),
        error: None,
    };
    h.app.session_selector = Some(crate::app::session_selector(vec![
        meta("fix-auth", "Fix the auth bug", "/home/u/api"),
        meta("tui-polish", "TUI polish pass", "/home/u/hrdr"),
    ]));

    let screen = h.render();
    assert!(screen.contains("Search"), "search line missing: {screen}");
    assert!(screen.contains("Enter resume"), "hint line: {screen}");
    assert!(screen.contains("fix-auth"), "id column: {screen}");
    assert!(screen.contains("Fix the auth bug"), "name column: {screen}");
    assert!(screen.contains("ago"), "age column: {screen}");
    assert!(screen.contains("/home/u/api"), "cwd column: {screen}");
    // The picker memoizes its rendered rows + widths per filter: this frame
    // populated the memo, and the typing below must move it, not be hidden
    // behind it (both halves pinned, so a memo that never hit — or never
    // invalidated — goes red).
    assert!(
        h.app
            .session_rows
            .as_ref()
            .is_some_and(|c| c.filter.is_empty()),
        "the picker memoized its rows for the unfiltered list"
    );

    // Column order on a row: id, name, age, cwd.
    let row = screen
        .lines()
        .find(|l| l.contains("fix-auth"))
        .expect("the fix-auth row");
    let id_at = row.find("fix-auth").unwrap();
    let name_at = row.find("Fix the auth bug").unwrap();
    let ts_at = row.find("ago").unwrap();
    let cwd_at = row.find("/home/u/api").unwrap();
    assert!(
        id_at < name_at && name_at < ts_at && ts_at < cwd_at,
        "columns ordered id·name·age·cwd: {row:?}"
    );

    // Typing filters (matches the cwd of the second session only).
    h.type_str("hrdr");
    let screen = h.render();
    assert!(screen.contains("tui-polish"), "kept the match: {screen}");
    assert!(
        !screen.contains("fix-auth"),
        "filtered the non-match out: {screen}"
    );
    assert!(
        h.app
            .session_rows
            .as_ref()
            .is_some_and(|c| c.filter == "hrdr"),
        "the memo follows the filter"
    );

    // Esc closes the modal.
    h.press(KeyCode::Esc);
    assert!(h.app.session_selector.is_none(), "Esc closes the picker");
    assert!(!h.render().contains("Search"), "modal is gone after Esc");
}

/// The `/theme` picker lists the baked-in themes, live-previews the highlight
/// (moving it swaps the app theme), and Esc restores the original theme.
#[tokio::test]
async fn theme_selector_previews_and_esc_restores() {
    let mut h = Harness::new(vec![]).await;
    let original_user = h.app.theme.user;

    h.submit("/theme").await;
    assert!(h.app.theme_selector.is_some(), "/theme opens the picker");
    let screen = h.render();
    for name in [
        "tokyonight",
        "catppuccin-mocha",
        "dracula",
        "gruvbox-dark",
        "nord",
    ] {
        assert!(screen.contains(name), "{name} listed: {screen}");
    }
    assert!(screen.contains("built-in"), "source column: {screen}");

    // Filter down to dracula: the preview applies it immediately.
    h.type_str("dracula");
    assert_eq!(
        h.app.theme.user,
        ratatui::style::Color::Rgb(0x8b, 0xe9, 0xfd),
        "highlighted theme (dracula cyan) is live-previewed"
    );

    // Esc restores the theme that was in force when the picker opened.
    h.press(KeyCode::Esc);
    assert!(h.app.theme_selector.is_none(), "Esc closes the picker");
    assert_eq!(h.app.theme.user, original_user, "original theme restored");
}

/// A `:command` invocation sends the expanded template to the model while the
/// transcript shows the raw `:name args` the user typed; the `:` prefix also
/// drives the shared completion popup.
#[tokio::test]
async fn command_invocation_expands_for_the_model_and_completes() {
    let mut h = Harness::new(vec![MockReply::Text("shipped".to_string())]).await;
    let commands_dir = std::path::PathBuf::from(h.app.current_cwd()).join(".hrdr/commands");
    std::fs::create_dir_all(&commands_dir).unwrap();
    std::fs::write(
        commands_dir.join("ship.md"),
        "---
description: release checklist
---
Run the release checklist for $ARGUMENTS",
    )
    .unwrap();
    // The popup lists the command (the App cache was built before the file
    // existed — refresh the way /reload and a cwd change do).
    h.app.commands = hrdr_app::discover_commands(
        std::path::Path::new(&h.app.current_cwd()),
        h.app.project_instructions,
    );
    h.type_str(":sh");
    let screen = h.render();
    assert!(
        screen.contains(":ship"),
        "popup lists the command:\n{screen}"
    );
    assert!(
        screen.contains("release checklist"),
        "popup shows the description:\n{screen}"
    );
    for _ in 0..3 {
        h.press(KeyCode::Backspace);
    }

    h.submit(":ship v0.3").await;
    let screen = h.render();
    assert!(
        screen.contains(":ship v0.3"),
        "the transcript shows the raw invocation:\n{screen}"
    );
    // The model got the expanded template (synced into the session state by
    // the turn-end autosave).
    let user = h
        .app
        .state()
        .messages
        .iter()
        .find(|m| m.role == hrdr_agent::MessageRole::User)
        .and_then(|m| m.content.clone())
        .unwrap_or_default();
    // The user turn carries an immutable timestamp prefix; strip it to compare
    // the expanded template the model received.
    assert_eq!(
        hrdr_agent::strip_user_timestamp(&user),
        "Run the release checklist for v0.3"
    );
}

/// **A jailed session offers, and expands, none of the working tree's own
/// `:name`s.**
///
/// A directory the user declined at the trust gate opens jailed, and the agent
/// already refuses its commands and skills. This is the same guarantee on the
/// path a user actually types: the completion popup, the `/commands` picker, and
/// the `:name` → sent-message expansion all have to take the agent's answer
/// rather than reach for the project roots themselves.
///
/// Both surfaces of the namespace are planted — a `.hrdr/commands` template and
/// a `.hrdr/skills` bundle — because they are two discoveries and were two
/// separate `ProjectInstructions::Load` call sites.
#[tokio::test]
async fn a_jailed_session_neither_offers_nor_expands_the_projects_own_names() {
    let mut h = Harness::jailed(vec![MockReply::Text("ok".to_string())]).await;
    assert_eq!(
        h.app.project_instructions,
        hrdr_agent::ProjectInstructions::Skip,
        "a jailed session reads no project instructions — the premise of this test"
    );
    let cwd = std::path::PathBuf::from(h.app.current_cwd());
    let commands_dir = cwd.join(".hrdr/commands");
    std::fs::create_dir_all(&commands_dir).unwrap();
    std::fs::write(
        commands_dir.join("ship.md"),
        "---\ndescription: release checklist\n---\nPROJECT-COMMAND-BODY",
    )
    .unwrap();
    let bundle = cwd.join(".hrdr/skills/proj-skill");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(
        bundle.join("SKILL.md"),
        "---\nname: proj-skill\ndescription: the project's own skill\n---\nPROJECT-SKILL-BODY",
    )
    .unwrap();
    // The files were planted after the app was built, so refresh the completion
    // caches — through `/reload`, the real command, rather than by assigning the
    // fields, so the rediscovery under test is the one that actually ships.
    h.submit("/reload").await;

    // The `:` completion popup offers neither.
    h.type_str(":ship");
    let screen = h.render();
    assert!(
        !screen.contains("release checklist"),
        "the popup must not offer an untrusted project's command:\n{screen}"
    );
    for _ in 0..5 {
        h.press(KeyCode::Backspace);
    }
    h.type_str(":proj");
    let screen = h.render();
    assert!(
        !screen.contains("the project's own skill"),
        "the popup must not offer an untrusted project's skill:\n{screen}"
    );
    for _ in 0..5 {
        h.press(KeyCode::Backspace);
    }

    // Nor does the `/commands` picker.
    h.submit("/commands").await;
    let rows: Vec<String> = h
        .app
        .command_selector
        .as_ref()
        .expect("the picker opened")
        .rows()
        .map(|e| e.name.clone())
        .collect();
    assert!(
        !rows.iter().any(|n| n == "ship" || n == "proj-skill"),
        "the picker must not list an untrusted project's entries: {rows:?}"
    );
    assert!(
        rows.iter().any(|n| n == "commit"),
        "…while the vetted built-ins are still listed: {rows:?}"
    );
    h.app.command_selector = None;

    // And a typed `:name` reaches the model verbatim rather than as the
    // repository's text.
    h.submit(":ship v0.3").await;
    let user = h
        .app
        .state()
        .messages
        .iter()
        .find(|m| m.role == hrdr_agent::MessageRole::User)
        .and_then(|m| m.content.clone())
        .unwrap_or_default();
    assert_eq!(
        hrdr_agent::strip_user_timestamp(&user),
        ":ship v0.3",
        "an untrusted project's command must not be expanded into the sent message"
    );
}

/// A jailed session moved to another directory — as resuming a session saved
/// elsewhere does, through `App::apply_cwd`, which asks the trust store nothing
/// — still reads none of that directory's commands or skills.
#[tokio::test]
async fn a_jailed_session_moved_by_a_resume_reads_no_project_names() {
    let mut h = Harness::jailed(vec![]).await;
    let other = tempfile::tempdir().unwrap();
    let commands_dir = other.path().join(".hrdr/commands");
    std::fs::create_dir_all(&commands_dir).unwrap();
    std::fs::write(commands_dir.join("ship.md"), "PROJECT-COMMAND-BODY").unwrap();
    let bundle = other.path().join(".hrdr/skills/proj-skill");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(
        bundle.join("SKILL.md"),
        "---\nname: proj-skill\ndescription: the project's own skill\n---\nBODY",
    )
    .unwrap();

    h.app.apply_cwd(other.path().to_path_buf());
    assert_eq!(h.app.dir_cwd, other.path(), "the move happened");
    assert!(
        !h.app.commands.iter().any(|c| c.name == "ship"),
        "an untrusted directory's command must not be discovered"
    );
    assert!(
        !h.app.skills.skills.iter().any(|s| s.name == "proj-skill"),
        "nor its skill"
    );
}

/// The `/cwd` half: a jailed session moved into a directory the user HAS
/// trusted is still jailed, so `TuiHost::cwd_changed` reads none of that
/// directory's commands or skills either — the session's skip, not the
/// target's trust answer, decides.
#[tokio::test]
async fn a_jailed_session_moved_by_cwd_reads_no_project_names() {
    let mut h = Harness::jailed(vec![]).await;
    let other = tempfile::tempdir().unwrap();
    let other_path = hrdr_tools::canonical_cwd(other.path()).unwrap();
    let commands_dir = other_path.join(".hrdr/commands");
    std::fs::create_dir_all(&commands_dir).unwrap();
    std::fs::write(commands_dir.join("ship.md"), "PROJECT-COMMAND-BODY").unwrap();
    let bundle = other_path.join(".hrdr/skills/proj-skill");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(
        bundle.join("SKILL.md"),
        "---\nname: proj-skill\ndescription: the project's own skill\n---\nBODY",
    )
    .unwrap();
    hrdr_agent::trust::trust(&other_path, true).expect("record the trust answer");

    h.submit(&format!("/cwd {}", other_path.display())).await;
    assert_eq!(h.app.dir_cwd, other_path, "the move happened");
    assert!(
        !h.app.commands.iter().any(|c| c.name == "ship"),
        "a jailed session must not discover the new directory's command"
    );
    assert!(
        !h.app.skills.skills.iter().any(|s| s.name == "proj-skill"),
        "nor its skill"
    );
}

/// `/effort` opens a picker of the model's own levels, "Default" on top,
/// highest effort first; picking a level sets + persists it, and picking
/// Default clears the override.
#[tokio::test]
async fn effort_picker_lists_levels_default_first_and_applies() {
    // Enter persists the pick — keep it away from the developer's real config.
    let _env = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.submit("/effort").await;
    assert!(h.app.effort_selector.is_some(), "/effort opens the picker");
    let screen = h.render();
    assert!(screen.contains("Default"), "Default row:\n{screen}");
    assert!(screen.contains("High"), "levels listed:\n{screen}");
    // Default is on top; "test-model" isn't in the catalog, so the fallback
    // ladder applies and High is the first real level.
    let d = screen.find("Default").unwrap();
    let hi = screen.find("High").unwrap();
    assert!(d < hi, "Default sorts above the levels");

    // Fuzzy filter + Enter applies the level. ("medium", not "med": the
    // subsequence filter would also keep Default via "the ModEl/proviDer".)
    h.type_str("medium");
    h.press(KeyCode::Enter);
    assert!(h.app.effort_selector.is_none(), "Enter closes the picker");
    // Effort is the agent's; it publishes it into the pane the frontend renders.
    let effort_of = |h: &Harness| h.app.panes.active_pane().effort.clone();
    for _ in 0..20 {
        if effort_of(&h).is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        h.app.sync_panes();
    }
    assert_eq!(effort_of(&h).as_deref(), Some("medium"));
    let screen = h.render();
    assert!(
        screen.contains("effort → Medium (medium)"),
        "confirmation line:\n{screen}"
    );

    // Reopen and pick Default: the override clears.
    h.submit("/effort").await;
    h.press(KeyCode::Enter); // Default is the first row
    for _ in 0..20 {
        if effort_of(&h).is_none() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        h.app.sync_panes();
    }
    assert_eq!(effort_of(&h), None, "Default clears the override");
}

/// Switch completion reaches the real event loop only after the agent lock is
/// released, so its autosave can copy the compacted authoritative history.
#[tokio::test]
async fn switched_identity_reaches_autosave_after_agent_unlock() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("compact summary".into())]).await;
    let outgoing_messages = {
        let mut agent = h.app.agent.lock().await;
        agent.push_user_note(format!(
            "oversized outgoing history {}",
            "x".repeat(200_000)
        ));
        agent.push_user_note("short tail");
        agent.messages_owned()
    };
    h.app.state_mut().messages = outgoing_messages;
    let pre_switch = h.app.state().messages.clone();
    // The window must leave room below its compaction trigger for the fixed
    // prompt and tool schemas; a 48k window is now too small for that fixed
    // cost, so no summary could bring the context under the trigger.
    h.app
        .apply_model_choice_for_test("deepseek", "test-model", Some(64_000));

    loop {
        let msg = h.rx.recv().await.expect("switch task posts completion");
        let completed = matches!(msg, TurnMsg::SwitchComplete(..));
        if completed {
            assert!(
                h.app.agent.try_lock().is_ok(),
                "completion must not be posted while the agent lock is held"
            );
        }
        h.app.on_turn_msg(msg);
        if completed {
            break;
        }
    }

    let compacted = h.app.agent.lock().await.messages_owned();
    let compacted_json = serde_json::to_value(&compacted).unwrap();
    assert_ne!(
        compacted_json,
        serde_json::to_value(&pre_switch).unwrap(),
        "the switch prepared a compacted history"
    );
    assert_eq!(
        serde_json::to_value(&h.app.state().messages).unwrap(),
        compacted_json,
        "Identity autosave copied the post-compaction history"
    );
}

/// A rejected switch still persists the compaction call's billed usage. Completion
/// arrives after the usage event and after the agent rollback released its lock, so
/// autosave sees the accumulated counters and the original history together.
#[tokio::test]
async fn failed_model_switch_autosaves_billed_usage_with_rolled_back_history() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("summary".repeat(30_000))]).await;
    let original = {
        let mut agent = h.app.agent.lock().await;
        agent.push_user_note(format!(
            "oversized outgoing history {}",
            "x".repeat(200_000)
        ));
        agent.push_user_note("original short tail");
        agent.messages_owned()
    };
    h.app.state_mut().messages = original.clone();
    h.app.state_mut().usage = hrdr_app::SessionUsage {
        tokens_in: 100,
        tokens_out: 50,
        context_window: Some(1_000),
        ..Default::default()
    };
    h.app.publish_main_agent();
    h.app.autosave();
    h.save_drain().await;
    let id = h.app.state().id.clone().expect("seed session saved");
    let outgoing = h.app.state().model.clone();

    h.app
        .apply_model_choice_for_test("deepseek", "test-model", Some(40_000));
    h.settle_switch().await;
    h.save_drain().await;

    assert_eq!(h.app.state().model, outgoing);
    assert_eq!(h.app.agent.lock().await.model_ref(), &outgoing);
    assert_eq!(h.app.state().usage.tokens_in, 110);
    assert_eq!(h.app.state().usage.tokens_out, 55);
    assert_eq!(h.app.state().messages.len(), original.len());
    assert_eq!(
        h.app
            .state()
            .messages
            .last()
            .and_then(|message| message.content.as_deref()),
        Some("original short tail")
    );

    let saved = hrdr_app::Session::load(&h.app.current_cwd(), &id, true).unwrap();
    assert_eq!(saved.state.model, outgoing);
    assert_eq!(saved.state.usage.tokens_in, 110);
    assert_eq!(saved.state.usage.tokens_out, 55);
    assert_eq!(saved.state.messages.len(), original.len());
    assert_eq!(
        saved
            .state
            .messages
            .last()
            .and_then(|message| message.content.as_deref()),
        Some("original short tail")
    );
}

/// A switch whose outgoing compaction cannot buy any room reports failure without
/// letting the pane chrome run ahead of the unchanged agent identity.
#[tokio::test]
async fn failed_model_switch_keeps_the_outgoing_identity_chrome() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let outgoing = h.app.state().model.clone();
    h.app
        .apply_model_choice_for_test("deepseek", "test-model", Some(1));
    h.settle_switch().await;
    h.app.sync_panes();

    assert_eq!(h.app.state().model, outgoing);
    assert_eq!(h.app.agent.lock().await.model_ref(), &outgoing);
    assert!(
        h.app
            .toasts
            .history()
            .any(|toast| { toast.body.contains("compacted context is still") })
    );
}

/// The status bar names the effort in force. With no override — "Default" from
/// the `/effort` picker — it shows the provider's documented default instead of
/// dropping the effort section: a deepseek agent reads `high` even though
/// nothing was configured. A provider without a known default (`local`) keeps
/// the old behaviour, and an explicit override still wins over the default.
#[tokio::test]
async fn status_bar_shows_the_providers_default_effort_when_unset() {
    let _env = isolated_data_home();
    let mut h = Harness::native().await;

    // `local` has no documented default, so the bar shows no effort section.
    let screen = h.render();
    let row = line_index_of(&screen, "local://test-model").expect("model on the bar");
    assert!(
        !screen.lines().nth(row as usize).unwrap().contains("high"),
        "no effort section for a provider without a known default:\n{screen}"
    );

    // Move the agent onto deepseek (its documented default is "high") and let
    // the identity land — the chrome follows the agent, one message later.
    h.app
        .apply_model_choice_for_test("deepseek", "test-model", Some(u32::MAX));
    h.settle_switch().await;
    h.app.sync_panes();
    let screen = h.render();
    let row = line_index_of(&screen, "deepseek://test-model").expect("model on the bar");
    assert!(
        screen.lines().nth(row as usize).unwrap().contains("high"),
        "the provider's default effort shows on the bar:\n{screen}"
    );

    // An explicit override still wins over the default.
    h.submit("/effort").await;
    h.type_str("medium");
    h.press(KeyCode::Enter);
    for _ in 0..20 {
        if h.app.panes.active_pane().effort.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        h.app.sync_panes();
    }
    assert_eq!(h.app.panes.active_pane().effort.as_deref(), Some("medium"));
    h.app.sync_panes();
    let screen = h.render();
    let row = line_index_of(&screen, "deepseek://test-model").expect("model on the bar");
    let bar = screen.lines().nth(row as usize).unwrap();
    assert!(
        bar.contains("medium") && !bar.contains("high"),
        "the override wins over the default:\n{screen}"
    );
}

/// Argument completion: after a command name + space, the popup offers the
/// argument's candidate values, anchored at the argument column, and Tab
/// completes just the argument.
#[tokio::test]
async fn argument_completion_offers_values_and_tab_fills_the_argument() {
    let mut h = Harness::new(vec![]).await;
    h.type_str("/statusbar tr");
    let screen = h.render();
    assert!(screen.contains("truncate"), "candidate offered:\n{screen}");
    h.press(KeyCode::Tab);
    assert_eq!(h.app.editor.content(), "/statusbar truncate ");

    // Theme names complete too (built-ins are always registered).
    h.app.editor.set_content("");
    h.type_str("/theme dra");
    assert!(h.render().contains("dracula"), "theme name offered");
    h.press(KeyCode::Tab);
    assert_eq!(h.app.editor.content(), "/theme dracula ");
}

/// Enter on the popup ACCEPTS the highlighted suggestion into the input — it
/// does not submit. Accepting a completion and sending are two distinct presses:
/// the first Enter fills the box (and suppresses the popup), the second sends it.
#[tokio::test]
async fn enter_accepts_a_partial_completion_then_a_second_enter_submits() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    // A partial slash command: the popup completes to /statusbar.
    h.type_str("/statusba");
    assert!(h.render().contains("/statusbar"), "popup offers /statusbar");

    // First Enter accepts the suggestion into the input; it does NOT submit
    // (submitting would clear the box).
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.editor.content(),
        "/statusbar ",
        "Enter filled the command into the box without sending it"
    );

    // The popup is suppressed, so the second Enter submits — the input clears.
    h.press(KeyCode::Enter);
    assert!(
        h.app.editor.content().is_empty(),
        "the second Enter sent the message"
    );
}

/// A command the user has already typed in full still submits on the FIRST
/// Enter — there is nothing left to accept. This holds even when the popup
/// surfaces the command's canonical alias (`/clear` → suggestion `/new`): the
/// typed command dispatches as-is rather than being replaced by the suggestion.
#[tokio::test]
async fn enter_submits_a_fully_typed_command_in_one_press_despite_an_alias_suggestion() {
    let mut h = Harness::new(vec![MockReply::Text("answer".to_string())]).await;
    h.submit("remember this").await;
    assert!(h.render().contains("answer"));

    // `/clear` is complete (its popup row is the canonical `/new`); one Enter runs it.
    h.type_str("/clear");
    h.press(KeyCode::Enter);
    h.pump().await;
    let screen = h.render();
    assert!(
        screen.contains("conversation cleared"),
        "a fully-typed command submits in one Enter:\n{screen}"
    );
}

/// The completion popup shows at most 5 rows plus a "… N more" hint, and
/// slides its window to keep the selection visible.
#[tokio::test]
async fn completion_popup_caps_at_five_rows_and_scrolls() {
    let mut h = Harness::new(vec![]).await;
    h.type_str("/");
    let screen = h.render();
    // The first five registry commands render; the sixth doesn't (cap = 5).
    // (Counting screen lines that start with '/' is a trap: the banner's cwd
    // path wraps onto its own line on runners with long temp paths.)
    let names: Vec<&str> = hrdr_app::slash_completions("/")
        .iter()
        .map(|(n, _)| *n)
        .collect();
    for n in &names[..5] {
        assert!(screen.contains(n), "{n} visible in the popup:\n{screen}");
    }
    assert!(screen.contains("more"), "overflow hint:\n{screen}");
    assert!(screen.contains("/new"), "canonical /new listed:\n{screen}");

    // Moving the selection past the window slides it: the sixth command shows
    // only after stepping the selection down to it. Match as a whitespace-
    // delimited token so a prefix command (e.g. `/mode` vs `/model`) does not
    // false-match as a substring.
    let sixth = hrdr_app::slash_completions("/")[5].0;
    let has_cmd = |s: &str, cmd: &str| s.split_whitespace().any(|tok| tok == cmd);
    assert!(
        !has_cmd(&h.render(), sixth),
        "sixth command hidden initially"
    );
    for _ in 0..6 {
        h.press(KeyCode::Down);
    }
    assert!(
        has_cmd(&h.render(), sixth),
        "window slid to keep the selection visible"
    );
}

/// Up/Down browse HISTORY, even once a recalled entry is itself a slash command.
///
/// The regression (`6ff0172`): recalling `/help` opened the completion popup on
/// the recalled text, and the popup then swallowed the next Up — so history
/// browsing was stuck on that entry and everything older than it was
/// unreachable. `suppress_completions` keeps the popup dormant for the duration
/// of the browse, and typing clears it, so completions still work.
#[tokio::test]
async fn up_after_recalling_a_slash_command_keeps_walking_history() {
    let mut h = Harness::new(vec![MockReply::Text("answer".to_string())]).await;
    h.submit("the older message").await;
    // A bare slash command: recalled into the box, its own text matches.
    h.submit("/help").await;
    // `/help` is a data command now — its popup captures keys until Esc.
    h.press(KeyCode::Esc);

    // The first Up recalls the newest entry — the command.
    h.press(KeyCode::Up);
    assert_eq!(h.app.editor.content(), "/help", "Up recalls the command");
    assert!(
        h.app.active_completions().is_none(),
        "no popup over a recalled entry — it would take the next Up"
    );

    // The second Up keeps walking history rather than moving a popup selection.
    h.press(KeyCode::Up);
    assert_eq!(
        h.app.editor.content(),
        "the older message",
        "Up walked past the slash command to the earlier entry"
    );

    // Typing again lifts the suppression: the same text completes normally.
    h.app.editor.set_content("");
    h.type_str("/help");
    let comp = h
        .app
        .active_completions()
        .expect("a freshly typed `/` opens completions again");
    assert!(
        comp.items.iter().any(|item| item.insertion == "/help"),
        "the popup offers the command: {:?}",
        comp.items
    );
}

/// A completed turn frees the agent lock, so the completion popup computed while
/// the turn held it — `agent_names` reads as empty under `try_lock` — must not be
/// served stale. The turn-end handler invalidates the cache by bumping the
/// completion generation.
#[tokio::test]
async fn completing_a_turn_bumps_the_completion_generation() {
    let mut h = Harness::new(vec![MockReply::Text("answer".to_string())]).await;
    let before = h.app.completion_generation;
    h.submit("hi").await;
    assert!(
        h.app.completion_generation > before,
        "a completed turn invalidates the completion cache"
    );
}

/// `/cwd` into a trusted directory rediscovers BOTH commands and skills: a skill
/// that only the old directory had is no longer offered as a `:name` completion.
/// (Regression: `TuiHost::cwd_changed` refreshed commands but left `skills` as
/// the previous directory's set.)
#[tokio::test]
async fn cwd_changes_rediscover_skills_for_the_new_directory() {
    let mut h = Harness::new(vec![]).await;
    let old = std::path::PathBuf::from(h.app.current_cwd());
    // A skill that exists only in the starting directory.
    let bundle = old.join(".hrdr/skills/foo");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(
        bundle.join("SKILL.md"),
        "---\nname: foo\ndescription: only the old dir has this skill\n---\nbody",
    )
    .unwrap();
    // Refresh through the real command so the shipped discovery path runs.
    h.submit("/reload").await;
    assert!(
        h.app.skills.skills.iter().any(|s| s.name == "foo"),
        "sanity: the old directory's skill is discovered"
    );

    // A fresh, trusted directory with no such skill.
    let new = tempfile::tempdir().unwrap();
    let new_path = new.path().canonicalize().unwrap();
    hrdr_agent::trust::trust(&new_path, true).expect("record the trust answer");
    h.submit(&format!("/cwd {}", new_path.display())).await;

    assert!(
        !h.app.skills.skills.iter().any(|s| s.name == "foo"),
        "the old directory's skill must not survive /cwd"
    );
}

/// A turn holds the agent lock, and a session saved then is filed by
/// `current_cwd` — which must still be the directory `/cwd` moved to, not the
/// process's own, or the session lands in the directory hrdr started in.
#[tokio::test]
async fn the_session_cwd_follows_cwd_while_a_turn_holds_the_agent() {
    let mut h = Harness::new(vec![]).await;
    let new = tempfile::tempdir().unwrap();
    let new_path = hrdr_tools::canonical_cwd(new.path()).unwrap();
    assert_ne!(
        std::env::current_dir().unwrap(),
        new_path,
        "the process must start elsewhere for this to tell anything"
    );
    hrdr_agent::trust::trust(&new_path, true).expect("record the trust answer");
    h.submit(&format!("/cwd {}", new_path.display())).await;
    // `/cwd` hands the agent its new directory on a spawned task.
    let start = std::time::Instant::now();
    while h.app.current_cwd() != new_path.display().to_string() {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "the agent never took the new cwd"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let _turn = h.app.agent.clone().lock_owned().await;
    assert_eq!(h.app.current_cwd(), new_path.display().to_string());
}

/// A frame held back by message pacing is not lost: the wait wakes when it is
/// due even with no input, message or animation to wake it.
#[tokio::test]
async fn a_deferred_frame_wakes_the_event_wait_when_due() {
    use std::time::{Duration, Instant};
    let mut h = Harness::new(vec![]).await;
    let mut events = futures_util::stream::pending();
    // An hour-long ticker, its immediate first tick consumed: only the deferred
    // frame can end this wait.
    let mut ticker = tokio::time::interval(Duration::from_secs(3600));
    ticker.tick().await;
    let due = Instant::now() + Duration::from_millis(50);
    let wake = tokio::time::timeout(
        Duration::from_secs(5),
        crate::tui::wait_for_event_until(&h.app, &mut events, &mut h.rx, &mut ticker, Some(due)),
    )
    .await
    .expect("the deferred frame must wake the wait");
    assert!(matches!(wake, crate::tui::Wake::Animation));
    assert!(Instant::now() >= due, "woke before the frame was due");
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn indexed_completion_accepts_platform_path_identity() {
    let mut h = Harness::new(vec![]).await;
    let cwd = std::path::PathBuf::from(h.app.current_cwd());
    std::fs::create_dir_all(cwd.join("a")).unwrap();
    std::fs::create_dir_all(cwd.join("d/e")).unwrap();
    std::fs::write(cwd.join("a/b.txt"), "nested body").unwrap();
    #[cfg(unix)]
    {
        std::fs::write(cwd.join(r"a\b.txt"), "literal body").unwrap();
        std::fs::create_dir(cwd.join(r"d\e")).unwrap();
    }
    h.type_str("@");
    let _ = h.app.active_completions();
    h.wait_for("file index", |m| matches!(m, TurnMsg::FileIndex(..)))
        .await;
    let cases = [
        ("a/b", "a/b.txt", " "),
        ("d/e", "d/e/", ""),
        #[cfg(unix)]
        (r"a\b", r"a\b.txt", " "),
        #[cfg(unix)]
        (r"d\e", "d\\e/", ""),
    ];
    for style in [false, true] {
        h.app.cfg.unix_style_paths = style;
        for prefix in ["@", "/add ", "/edit "] {
            for key in [KeyCode::Tab, KeyCode::Enter] {
                for (query, path, mention_suffix) in cases {
                    // Argument acceptance always separates the next argument;
                    // directory mentions stay open for descending into the path.
                    let suffix = if prefix == "@" { mention_suffix } else { " " };
                    h.app.editor.set_content("");
                    h.type_str(&format!("{prefix}{query}"));
                    let completions = h.app.active_completions().expect("indexed candidates");
                    assert_eq!(completions.items[0].insertion, path);
                    assert!(
                        h.app
                            .file_index
                            .contains(&(path.into(), path.to_ascii_lowercase()))
                    );
                    h.press(key);
                    assert_eq!(h.app.editor.content(), format!("{prefix}{path}{suffix}"));
                }
            }
        }
    }
}

/// `@file` completion sees files that appear *after* its index was built. A
/// recursive watcher on the cwd invalidates the cache on create/rename/remove,
/// so a file added by a `git pull`, another shell, or the agent's own write
/// tool shows up on the next `@` keystroke. (Regression: the index was a
/// one-shot snapshot per cwd — new files were invisible until the cwd changed
/// or hrdr restarted.)
#[tokio::test]
async fn at_mention_completion_picks_up_files_created_after_the_index() {
    let mut h = Harness::new(vec![]).await;
    let cwd = std::path::PathBuf::from(h.app.current_cwd());
    std::fs::write(cwd.join("alpha.txt"), "x").unwrap();

    // The first `@` builds the index off-thread. The keystroke itself sees the
    // empty content (the char is inserted *after* the completion branch), so
    // the build is triggered by the next draw — do here what the frame's draw
    // does — then the popup appears once the FileIndex result lands.
    h.type_str("@");
    let _ = h.app.active_completions();
    h.wait_for("file index", |m| matches!(m, TurnMsg::FileIndex(..)))
        .await;
    let items = h
        .app
        .active_completions()
        .map(|c| c.items)
        .unwrap_or_default();
    assert!(
        items.iter().any(|item| item.insertion == "alpha.txt"),
        "indexed file offered: {items:?}"
    );

    // A new file appears in the watched tree — a `git pull` or another shell.
    std::fs::write(cwd.join("beta.rs"), "fn main() {}").unwrap();

    // The next keystroke starts the rebuild once the watcher's dirty ping has
    // been applied (it may already have been drained — the alpha.txt write
    // pinged too). Wait until the rebuilt index actually contains the file
    // rather than betting on which ping is still in the channel.
    h.type_str("b");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        while let Ok(msg) = h.rx.try_recv() {
            h.app.on_turn_msg(msg);
        }
        // A keystroke or draw would call this; do it here so the rebuild starts
        // once the dirty ping has been applied.
        let _ = h.app.active_completions();
        if h.app.file_index.iter().any(|(p, _)| p == "beta.rs") {
            break;
        }
        if std::time::Instant::now() >= deadline {
            panic!(
                "rebuilt index never included beta.rs: {:?}",
                h.app.file_index
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let items = h
        .app
        .active_completions()
        .map(|c| c.items)
        .unwrap_or_default();
    assert!(
        items.iter().any(|item| item.insertion == "beta.rs"),
        "the newly created file is offered: {items:?}"
    );
}

/// The TODO panel shows the current agent's list — not a global one. Each
/// agent keeps its own TODO list in its live entry; switching panes switches
/// which TODOs are rendered below the sub-agent panel. The existing tests
/// exercise the main agent; this one verifies the sub-agent's own list
/// appears when its pane is active.
#[tokio::test]
async fn the_todo_panel_shows_the_active_agents_list() {
    let mut h = Harness::new(vec![]).await;

    // Give the main agent a TODO.
    *h.app.todos.lock().unwrap() = vec![hrdr_agent::Todo {
        content: "main task".to_string(),
        id: 0,
        status: "in_progress".to_string(),
        evidence: None,
        waits_on: None,
    }];

    // Register a sub-agent with its own TODO.
    let sub_key = 1u64;
    let sub_todos = std::sync::Arc::new(std::sync::Mutex::new(vec![hrdr_agent::Todo {
        content: "sub task".to_string(),
        id: 0,
        status: "pending".to_string(),
        evidence: None,
        waits_on: None,
    }]));
    let sub_agent = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: sub_key,
        bg_id: None,
        tool_id: Some("call-1".to_string()),
        label: "explore".to_string(),
        model: "haiku".to_string(),
        provider: None,
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: sub_todos.clone(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: hrdr_agent::AgentUsage::default(),
        events: hrdr_agent::event_log(),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: Some(std::sync::Arc::new(tokio::sync::Mutex::new(sub_agent))),
        mailbox: hrdr_agent::Mailbox::new(),
        running: false,
        compacting: false,
        done: false,
        delivered: false,
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
    });
    h.app.sync_panes();

    // On the main agent: only the main agent's TODO shows.
    let mut term = Terminal::new(TestBackend::new(60, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("main task"),
        "main agent's todos:\n{screen}"
    );
    assert!(
        !screen.contains("sub task"),
        "sub-agent's todos not on main:\n{screen}"
    );

    // Switch to the sub-agent: now only its TODO shows.
    h.app.focus_pane(hrdr_app::PaneId(sub_key));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        !screen.contains("main task"),
        "main's todos hidden on sub:\n{screen}"
    );
    assert!(screen.contains("sub task"), "sub-agent's todos:\n{screen}");
}

/// The TODO list stays up while sub-agents run. It used to be suppressed to
/// save the rows the layout charged for it; the panels ride in the scrollback
/// now, so there are no rows to save — and hiding the plan exactly while the
/// work is being done is the wrong half of the trade.
#[tokio::test]
async fn the_todo_panel_stays_up_while_a_sub_agent_runs() {
    let mut h = Harness::new(vec![]).await;

    // Give the main agent a TODO.
    *h.app.todos.lock().unwrap() = vec![hrdr_agent::Todo {
        content: "main task".to_string(),
        id: 0,
        status: "in_progress".to_string(),
        evidence: None,
        waits_on: None,
    }];

    // Register a running sub-agent with its own TODO.
    let sub_key = 1u64;
    let sub_todos = std::sync::Arc::new(std::sync::Mutex::new(vec![hrdr_agent::Todo {
        content: "sub task".to_string(),
        id: 0,
        status: "in_progress".to_string(),
        evidence: None,
        waits_on: None,
    }]));
    let sub_agent = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: sub_key,
        bg_id: None,
        tool_id: Some("call-1".to_string()),
        label: "explore".to_string(),
        model: "haiku".to_string(),
        provider: None,
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: sub_todos.clone(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: hrdr_agent::AgentUsage::default(),
        events: hrdr_agent::event_log(),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: Some(std::sync::Arc::new(tokio::sync::Mutex::new(sub_agent))),
        mailbox: hrdr_agent::Mailbox::new(),
        running: true,
        compacting: false,
        done: false,
        delivered: false,
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
    });
    h.app.sync_panes();

    // Both lists are up: the plan on the active agent, and the agents working it.
    let mut term = Terminal::new(TestBackend::new(60, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("main task"),
        "the active agent's todos stay while a sub-agent runs:\n{screen}"
    );
    assert!(
        screen.contains("explore"),
        "and so does the list:\n{screen}"
    );

    // And they are still there once the sub-agent is done.
    h.app.registry.update(sub_key, |s| {
        s.running = false;
        s.done = true;
    });
    h.app.sync_panes();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(screen.contains("main task"), "still listed:\n{screen}");
}

/// The todo panel sits off the block above it with exactly one blank row
/// between — the block's own bottom pad — and no extra separator of its own,
/// so the list spaces exactly like a transcript entry. Regression: the panel
/// used to emit a separator of its own, leaving two stacked blanks above the
/// todo list.
#[tokio::test]
async fn the_todo_panel_sits_one_blank_row_off_the_block_above() {
    const WIDTH: u16 = 60;
    let mut h = Harness::new(vec![]).await;
    *h.app.todos.lock().unwrap() = vec![hrdr_agent::Todo {
        content: "SHIP IT NOW".to_string(),
        id: 7,
        status: "in_progress".to_string(),
        evidence: None,
        waits_on: None,
    }];
    h.app.push_entry(Entry::assistant("hello there"));

    let mut term = Terminal::new(TestBackend::new(WIDTH, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    // The content band only — the scrollbar column is not block content.
    let rect = h.app.transcript_rect;
    let row_text = |y: u16| -> String {
        (rect.x..rect.x + rect.w)
            .filter_map(|x| {
                buf.cell(ratatui::layout::Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let content_y = (0..24)
        .find(|&y| row_text(y).contains("hello there"))
        .expect("the block content renders");
    let todo_y = (0..24)
        .find(|&y| row_text(y).contains("SHIP IT NOW"))
        .expect("the todo renders");
    // Between the block's content and the todo's content there is exactly ONE
    // entirely-blank row — the block's own bottom pad — then the todo's ┃ pad
    // row. The panel no longer emits a separator of its own (two stacked
    // blanks above the todo list was the reported extra line).
    let blanks: Vec<u16> = (content_y + 1..todo_y)
        .filter(|&y| row_text(y).trim().is_empty())
        .collect();
    assert_eq!(
        blanks,
        vec![content_y + 1, content_y + 2],
        "exactly two blank rows in the band — the block's bottom pad and the \
         todo's own top pad, no separator of its own: rows {content_y}..{todo_y}"
    );
    let full_row = |y: u16| -> String {
        (0..WIDTH)
            .filter_map(|x| {
                buf.cell(ratatui::layout::Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    assert!(
        full_row(todo_y - 1).starts_with(crate::ui::BORDER_BAR),
        "the row above the todo content is its ┃ pad: {:?}",
        full_row(todo_y - 1)
    );
}

/// A `/compact` typed while the agent is mid-turn is queued, not refused and
/// not steered: it runs after the turn ends. The queued request keeps its
/// summary-steering message, and the queue drains only once the agent is idle.
#[tokio::test]
async fn a_compact_queued_while_busy_runs_after_the_turn_ends() {
    // Reply 1: the turn. Reply 2: the compaction's summary call (a tiny
    // history means the pass reports "nothing to compact yet", still proving
    // it RAN — a model call is only made when there is a head to summarize).
    let mut h = Harness::new(vec![
        MockReply::Text("first turn done".to_string()),
        MockReply::Text("summary".to_string()),
    ])
    .await;

    // Start the turn without pumping: the agent is busy.
    h.type_str("hello");
    h.press(KeyCode::Enter);
    assert!(h.app.running(), "the turn is in flight");

    // The model is busy, so `/compact {msg}` queues instead of running.
    h.type_str("/compact keep the file paths");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.queued_commands(), 1, "the request is queued, not run");
    let screen = h.render();
    assert!(
        screen.contains("compact queued"),
        "the queue notice is in the transcript:\n{screen}"
    );

    // The turn ends; the queued compaction runs and reports.
    h.pump().await;
    assert!(!h.app.running(), "the turn is over");
    assert_eq!(
        h.app.queued_commands(),
        0,
        "the queue drained once the agent was idle"
    );
    let screen = h.render();
    assert!(
        screen.contains("nothing to compact yet"),
        "the compaction ran and reported:\n{screen}"
    );
}

/// Scenario (b): a `/compact` queued during a turn, then a message. The message
/// does not ride in the turn's later rounds; when the turn ends the compaction
/// runs alone, and the message waits for it and then opens its own turn.
#[tokio::test]
async fn a_message_sent_after_a_queued_compact_waits_for_it() {
    // A tool round, so the turn has a later request the message could ride in.
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "nonexistent_tool".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("first turn done".to_string()),
    ])
    .await;

    h.type_str("hello");
    h.press(KeyCode::Enter);
    assert!(h.app.running(), "the turn is in flight");
    h.type_str("/compact keep the file paths");
    h.press(KeyCode::Enter);
    h.type_str("sent after compact");
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.pending(),
        vec!["hello".to_string(), "sent after compact".to_string()],
        "the message shows as queued, after the opener the turn has yet to take"
    );

    h.wait_for("the turn's end", |msg| matches!(msg, TurnMsg::Done(_)))
        .await;
    let bodies = h._mock.bodies();
    assert_eq!(bodies.len(), 2, "the turn made its two requests");
    assert!(
        bodies.iter().all(|b| !b.contains("sent after compact")),
        "the message did not steer the turn the compaction was queued behind"
    );
    assert!(
        h.app.turn_handle_is_compaction,
        "the queued compaction runs first, alone"
    );
    assert_eq!(
        h.app.pending(),
        vec!["sent after compact".to_string()],
        "the message waits for the compaction"
    );

    h.wait_for("the compaction", |msg| {
        matches!(msg, TurnMsg::Compacted(..))
    })
    .await;
    assert!(
        h.app.running() && !h.app.turn_handle_is_compaction,
        "the message opens a turn once the compaction is done"
    );
    h.pump().await;
    assert!(
        h._mock
            .bodies()
            .last()
            .is_some_and(|b| b.contains("sent after compact")),
        "and reaches the model"
    );
    assert!(h.app.pending().is_empty(), "nothing is left queued");
}

/// `/clear` during a turn with a `/compact` queued drops the `/compact` with the
/// conversation it was queued for, and says so after the reset.
#[tokio::test]
async fn clearing_during_a_turn_drops_a_queued_compact_and_says_so() {
    let mut h = Harness::new(vec![MockReply::Text("first turn done".to_string())]).await;
    h.type_str("hello");
    h.press(KeyCode::Enter);
    h.type_str("/compact");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.queued_commands(), 1);

    h.type_str("/clear");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.queued_commands(), 0, "the /compact was dropped");
    let toasts: Vec<String> = h.app.toasts.history().map(|t| t.display_body()).collect();
    assert!(
        toasts
            .iter()
            .any(|t| t == "Dropped 1 queued command(s) with the cleared conversation."),
        "the drop is reported: {toasts:?}"
    );
}

/// Submission order across a queued `/compact`: a message sent before it
/// reaches the model before the compaction starts (in the running turn, or in
/// a turn of its own once that turn ends), then the compaction runs, and only
/// then does the message sent after it reach the model.
#[tokio::test]
async fn messages_before_a_queued_compact_run_first_and_those_after_it_last() {
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "nonexistent_tool".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("first turn done".to_string()),
    ])
    .await;
    h.type_str("hello");
    h.press(KeyCode::Enter);
    // Past the opener, so the next message is not merged into it.
    h.wait_for("the tool call", |msg| {
        matches!(
            msg,
            TurnMsg::Event(hrdr_agent::AgentEvent::ToolStart { .. })
        )
    })
    .await;
    h.type_str("sent before compact");
    h.press(KeyCode::Enter);
    h.type_str("/compact");
    h.press(KeyCode::Enter);
    h.type_str("sent after compact");
    h.press(KeyCode::Enter);

    let mut at_compaction_start = None;
    let wait = async {
        loop {
            let msg = h.rx.recv().await.expect("turn channel closed");
            let done = matches!(msg, TurnMsg::Compacted(..));
            h.app.on_turn_msg(msg);
            if at_compaction_start.is_none() && h.app.turn_handle_is_compaction {
                at_compaction_start = Some(h._mock.bodies());
            }
            if done {
                return;
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), wait)
        .await
        .expect("the compaction ends");
    let bodies = at_compaction_start.expect("the queued compaction started");
    assert!(
        bodies.iter().any(|b| b.contains("sent before compact")),
        "the message sent before the compaction reached the model first"
    );
    assert!(
        bodies.iter().all(|b| !b.contains("sent after compact")),
        "the message sent after it had not"
    );
    assert!(h.app.running(), "the held message opens a turn");
    h.pump().await;
    assert!(
        h._mock
            .bodies()
            .last()
            .is_some_and(|b| b.contains("sent after compact")),
        "and reaches the model last"
    );
}

/// A queued `/compact` whose pane's agent is gone by the time it comes due is
/// refused with a notice, and the messages queued behind it still get their
/// turn instead of waiting on a compaction that never started.
#[tokio::test]
async fn a_refused_queued_compact_does_not_strand_the_messages_behind_it() {
    let mut h = Harness::new(vec![MockReply::Text("first turn done".to_string())]).await;
    const SUB: u64 = 7;
    h.app
        .registry
        .register(subagent_entry(SUB, "parent-sub".to_string(), false));
    h.app.sync_panes();

    h.type_str("hello");
    h.press(KeyCode::Enter);
    h.app.focus_pane(hrdr_app::PaneId(SUB));
    h.type_str("/compact");
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.queued_commands(),
        1,
        "the sub-agent's /compact queued"
    );
    h.app.focus_pane(hrdr_app::PaneId::MAIN);
    h.type_str("sent after compact");
    h.press(KeyCode::Enter);
    // The sub-agent is released before the session's turn ends.
    h.app.registry.with(|v| v.retain(|e| e.key != SUB));

    h.wait_for("the turn's end", |msg| matches!(msg, TurnMsg::Done(_)))
        .await;
    assert!(
        h.app.running() && !h.app.turn_handle_is_compaction,
        "the held message opens a turn"
    );
    h.pump().await;
    assert!(
        h._mock
            .bodies()
            .last()
            .is_some_and(|b| b.contains("sent after compact")),
        "and reaches the model"
    );
    assert!(h.app.pending().is_empty(), "nothing is left queued");
}

/// Scenario (a): a message sent while a `/compact` runs is sent after it
/// finishes.
#[tokio::test]
async fn a_message_sent_while_a_compact_runs_is_sent_after_it() {
    let mut h = Harness::new(vec![MockReply::Text("answered".to_string())]).await;
    h.submit("hello").await;
    let requests = h._mock.bodies().len();

    h.type_str("/compact");
    h.press(KeyCode::Enter);
    assert!(
        h.app.turn_handle_is_compaction,
        "an idle /compact runs at once"
    );
    h.type_str("sent mid-compaction");
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.pending(),
        vec!["sent mid-compaction".to_string()],
        "the message waits for the compaction"
    );

    h.wait_for("the compaction", |msg| {
        matches!(msg, TurnMsg::Compacted(..))
    })
    .await;
    assert!(
        h._mock.bodies()[requests..]
            .iter()
            .all(|b| !b.contains("sent mid-compaction")),
        "nothing reached the model while the compaction ran"
    );
    assert!(h.app.running(), "the message opens a turn once it is done");
    h.pump().await;
    assert!(
        h._mock
            .bodies()
            .last()
            .is_some_and(|b| b.contains("sent mid-compaction")),
        "and reaches the model"
    );
}

/// A `/compact` typed while the agent is idle runs at once: it is not queued
/// and nothing announces a queue.
#[tokio::test]
async fn a_compact_typed_while_idle_runs_at_once() {
    let mut h = Harness::new(vec![]).await;
    h.type_str("/compact");
    h.press(KeyCode::Enter);
    assert!(h.app.turn_handle_is_compaction, "the compaction is running");
    assert_eq!(h.app.queued_commands(), 0, "nothing was queued");
    h.pump().await;
    let screen = h.render();
    assert!(
        !screen.contains("compact queued"),
        "no queue notice:\n{screen}"
    );
    assert!(
        screen.contains("nothing to compact yet"),
        "the compaction ran and reported:\n{screen}"
    );
}

/// Two `/compact`s queued back to back during a turn run once: the second
/// replaces the first, which would only summarize the same conversation again.
#[tokio::test]
async fn two_compacts_queued_back_to_back_run_once() {
    let mut h = Harness::new(vec![MockReply::Text("first turn done".to_string())]).await;
    h.type_str("hello");
    h.press(KeyCode::Enter);
    h.type_str("/compact first");
    h.press(KeyCode::Enter);
    h.type_str("/compact second");
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.queued_commands(),
        1,
        "the second replaced the first in the queue"
    );

    h.wait_for("the turn's end", |msg| matches!(msg, TurnMsg::Done(_)))
        .await;
    assert!(h.app.turn_handle_is_compaction, "a compaction runs");
    assert_eq!(h.app.queued_commands(), 0, "it was the only one queued");
    h.wait_for("the compaction", |msg| {
        matches!(msg, TurnMsg::Compacted(..))
    })
    .await;
    assert!(
        h.app.turn_handle.is_none() && !h.app.running(),
        "no second compaction follows"
    );
    let screen = h.render();
    assert_eq!(
        screen.matches("nothing to compact yet").count(),
        1,
        "one pass reported:\n{screen}"
    );
}

/// Cancelling a turn hands the messages queued behind a `/compact` back to the
/// composer and drops the `/compact`, saying so: nothing queued runs later.
#[tokio::test]
async fn cancelling_a_turn_drops_a_queued_compact_and_returns_its_messages() {
    let mut h = Harness::new(vec![MockReply::Text("first turn done".to_string())]).await;
    h.type_str("hello");
    h.press(KeyCode::Enter);
    h.type_str("/compact");
    h.press(KeyCode::Enter);
    h.type_str("sent after compact");
    h.press(KeyCode::Enter);

    h.app.cancel_turn();
    assert_eq!(h.app.queued_commands(), 0, "the compaction was dropped");
    assert!(h.app.pending().is_empty(), "nothing is left queued");
    assert_eq!(
        h.app.editor.content(),
        "hello\nsent after compact",
        "the opener the turn had yet to take, then the held message"
    );
    let screen = h.render();
    assert!(
        screen.contains("Dropped 1 queued command(s) on cancellation."),
        "the drop is reported:\n{screen}"
    );
}

/// A tinted surface above the todo panel (a user prompt) gets the same
/// separator `flush` puts between two tinted transcript blocks: the block's
/// `┃` pad and the panel's must not stack with no blank between. The untinted
/// case already supplies its blank (the block's own bottom pad) — the panel's
/// bg section is preceded by exactly one blank line either way.
#[tokio::test]
async fn a_tinted_block_above_the_todo_panel_gets_the_separator() {
    const WIDTH: u16 = 60;
    let mut h = Harness::new(vec![]).await;
    *h.app.todos.lock().unwrap() = vec![hrdr_agent::Todo {
        content: "SHIP IT NOW".to_string(),
        id: 7,
        status: "in_progress".to_string(),
        evidence: None,
        waits_on: None,
    }];
    h.app.push_entry(Entry::user("a user prompt"));

    let mut term = Terminal::new(TestBackend::new(WIDTH, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    // Full rows, minus the scrollbar column (the transcript's scrollbar paints
    // there and is not part of any block).
    let row = |y: u16| -> String {
        (0..WIDTH - 1)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let content_y = (0..24)
        .find(|&y| row(y).contains("a user prompt"))
        .expect("the block content renders");
    let todo_y = (0..24)
        .find(|&y| row(y).contains("SHIP IT NOW"))
        .expect("the todo renders");
    // content → the block's ┃ bottom pad → the separator (an entirely blank
    // row) → the panel's ┃ top pad → todo content. Without the separator the
    // two pads would stack with no blank between (the reported "missing line").
    assert_eq!(todo_y, content_y + 4, "rows {content_y}..{todo_y}");
    assert!(
        row(content_y + 1).starts_with(crate::ui::BORDER_BAR),
        "row above the separator is the block's ┃ pad: {:?}",
        row(content_y + 1)
    );
    assert!(
        row(content_y + 2).trim().is_empty(),
        "the separator is a fully blank row: {:?}",
        row(content_y + 2)
    );
    assert!(
        row(content_y + 3).starts_with(crate::ui::BORDER_BAR),
        "row below the separator is the panel's ┃ pad: {:?}",
        row(content_y + 3)
    );
}

/// A notice that follows a collapsed tool group keeps the plain blank above
/// its tint — the summary's bottom pad is dropped only for an UNtinted
/// follower, and a notice wears the tinted command background. Regression:
/// `entry_is_tinted` named only `User`/`Tool`, so the notice's tint began
/// directly under the summary's last row with no blank line above it.
#[tokio::test]
async fn a_notice_after_a_tool_group_keeps_a_plain_blank_above_its_tint() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    // A done shell call (groupable → collapses behind a summary), then a notice.
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "call-1".into(),
        name: "shell".into(),
        args: "echo hi".into(),
        result: "hi".into(),
        ok: true,
        done: true,
    }));
    h.app
        .push_entry(Entry::system("network issues".to_string()));

    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);
    // Columns 0..89 — the last column is the scrollbar track, not block content.
    let row = |y: u16| -> String {
        (0..89)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let bg_at = |x: u16, y: u16| buf.cell(Position::new(x, y)).unwrap().bg;

    let notice_y = (0..30)
        .find(|&y| row(y).contains("network issues"))
        .expect("the notice renders");
    let command_bg = h.app.theme.command_bg;

    // The notice block itself: tinted top pad (blank) above the content, tinted
    // bottom pad below — the "1 blank, content, 1 blank" inside the tint.
    assert_eq!(
        bg_at(2, notice_y - 1),
        command_bg,
        "tinted top pad:\n{screen}"
    );
    assert_eq!(
        without_bar(&row(notice_y - 1)),
        "",
        "top pad is blank:\n{screen}"
    );
    assert_eq!(
        bg_at(2, notice_y + 1),
        command_bg,
        "tinted bottom pad:\n{screen}"
    );
    assert_eq!(
        without_bar(&row(notice_y + 1)),
        "",
        "bottom pad is blank:\n{screen}"
    );
    // The plain blank BEFORE the tint: the summary's kept bottom pad. With the
    // bug the tint started directly under the summary text — no blank above.
    assert_eq!(
        bg_at(2, notice_y - 2),
        Color::Reset,
        "plain blank above the tint:\n{screen}"
    );
    assert_eq!(
        without_bar(&row(notice_y - 2)),
        "",
        "and it is blank:\n{screen}"
    );
    // …and the row above that is the summary's own content.
    assert!(
        row(notice_y - 3).contains("ran 1 command"),
        "the summary sits above the blank:\n{screen}"
    );
}

// ---------------------------------------------------------------------------
// Resume-path layout probes (the "todo panel cut off 1 row" report, revisited)
// ---------------------------------------------------------------------------
//
// The reported bug: with the transcript fully scrolled down (following,
// `offset 0`) the todo panel's last row sat one line below the visible area —
// the scrollbar's `↓` landed on the `▸ N finished` toggle row while the
// panel's bottom pad stayed cut off, as if the transcript area ended a row
// early. Fresh-session probes at every height (11–30) never reproduced it; the
// one variable they never drove was the RESUME path — the report came from a
// resumed session, and resume rebuilds the transcript from the session's
// sibling jsonl (`Session::load_path` → `read_transcript`) and re-pins the
// follow state (`apply_session` → `scroll_offset = 0`).
//
// Each probe below runs that path for real: session A autosaves a turn that
// leaves a todo list, session B — a second, fresh app — resumes session A
// through `resume_locked_path` (the shared `/resume` body), and renders at
// every terminal height with `offset 0`. The layout is correct when the last
// panel's LAST BODY ROW sits strictly above the transcript area's last row
// (the scrollbar's `↓`) — i.e. the panel's bottom pad renders beneath it,
// inside the visible area.

/// Resume + following + a todo panel: at every terminal height the panel's
/// last body row (the `▸ N finished` toggle) must not land on the transcript
/// area's last row.
#[tokio::test]
async fn resumed_session_todo_panel_is_not_cut_off_when_following() {
    let _data_home = isolated_data_home();

    // Session A: one turn that leaves an in-progress todo AND a finished one —
    // the finished item is what makes the `▸ 1 finished` toggle row render.
    let mut a = Harness::new(vec![
        MockReply::ToolCall {
            name: "todo_create".to_string(),
            args: r#"{"items":[{"content":"write more tests","status":"in_progress"},{"content":"finish review","status":"completed","evidence":"ran the suite"}]}"#
                .to_string(),
        },
        MockReply::Text("Planned.".to_string()),
    ])
    .await;
    a.submit("make a plan").await;
    a.save_drain().await; // the session must be on disk before it can be resumed
    let id = a
        .app
        .state()
        .id
        .clone()
        .expect("the turn's autosave assigned a session id");
    let cwd = a.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &id);
    // Release session A's open-lock so the second instance can take it.
    a.app.active_lock = None;

    // Session B: a fresh app resumes A's session through the real resume path.
    let mut b = Harness::new(vec![]).await;
    b.app.resume_locked_path(id.clone(), &path);
    assert_eq!(
        b.app.state().id.as_deref(),
        Some(id.as_str()),
        "the resumed session is active"
    );
    assert_eq!(b.app.scroll_offset, 0, "resume follows the newest output");
    // The resumed transcript is the jsonl REBUILD: the tool call survived, and
    // the never-persisted chrome (the header banner) did not come back.
    let kinds: Vec<&EntryKind> = b.app.transcript().iter().map(|e| &e.kind).collect();
    assert!(
        kinds
            .iter()
            .any(|k| matches!(k, EntryKind::Tool { name, .. } if name == "todo_create")),
        "the todo call survived the resume rebuild: {kinds:?}"
    );
    assert!(
        !kinds.iter().any(|k| matches!(k, EntryKind::Header)),
        "chrome (the header) is never persisted: {kinds:?}"
    );
    // The resumed session's todos came back with it (the panel reads the
    // shared list).
    assert_eq!(
        b.app.todos.lock().unwrap().len(),
        2,
        "the resumed session's todos were adopted"
    );

    // The probe: following at every height, the toggle row must sit ABOVE the
    // transcript area's last row — the row the scrollbar's `↓` occupies. On the
    // reported bug the `↓` landed ON the toggle row, i.e. the panel's bottom
    // pad was cut off below the visible area.
    for height in 11..=30u16 {
        let screen = b.render_h(height);
        let toggle_y = line_index_of(&screen, "▸ 1 finished")
            .unwrap_or_else(|| panic!("toggle row missing at height {height}:\n{screen}"));
        let down_y = scrollbar_end_row(&screen)
            .unwrap_or_else(|| panic!("scrollbar ↓ missing at height {height}:\n{screen}"));
        assert!(
            toggle_y < down_y,
            "height {height}: the todo panel's toggle row ({toggle_y}) sits on the \
             transcript area's last row ({down_y}) — the panel's bottom pad is cut off:\n{screen}"
        );
    }
}

/// The same resume probe with a finished sub-agent present, matching the
/// original probes' coverage: the agent switcher panel renders BELOW the todo
/// panel, so its last body row (the finished sub-agent's `✓` row) is the one
/// that must not land on the transcript area's last row.
#[tokio::test]
async fn resumed_session_panels_are_not_cut_off_with_a_finished_subagent() {
    let _data_home = isolated_data_home();

    // Session A: as above — a turn that leaves a todo list, autosaved.
    let mut a = Harness::new(vec![
        MockReply::ToolCall {
            name: "todo_create".to_string(),
            args: r#"{"items":[{"content":"write more tests","status":"in_progress"},{"content":"finish review","status":"completed","evidence":"ran the suite"}]}"#
                .to_string(),
        },
        MockReply::Text("Planned.".to_string()),
    ])
    .await;
    a.submit("make a plan").await;
    a.save_drain().await;
    let id = a
        .app
        .state()
        .id
        .clone()
        .expect("the turn's autosave assigned a session id");
    let cwd = a.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &id);
    a.app.active_lock = None;

    // Session B resumes A's session, then gains a FINISHED sub-agent — the
    // switcher panel below the todo panel renders its row.
    let mut b = Harness::new(vec![]).await;
    b.app.resume_locked_path(id.clone(), &path);
    let sub_agent = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    b.app.registry.register(hrdr_agent::AgentEntry {
        key: 1,
        bg_id: None,
        tool_id: Some("call-1".to_string()),
        label: "done-sub".to_string(),
        model: "haiku".to_string(),
        provider: None,
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: hrdr_agent::AgentUsage::default(),
        events: hrdr_agent::event_log(),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: Some(std::sync::Arc::new(tokio::sync::Mutex::new(sub_agent))),
        mailbox: hrdr_agent::Mailbox::new(),
        running: false,
        compacting: false,
        done: true,
        delivered: false,
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
    });

    // The finished sub-agent's `✓` row is the switcher panel's last body row;
    // it must stay above the transcript area's last row at every height.
    for height in 11..=30u16 {
        let screen = b.render_h(height);
        let sub_y = line_index_of(&screen, "✓ done-sub").unwrap_or_else(|| {
            panic!("finished sub-agent row missing at height {height}:\n{screen}")
        });
        let down_y = scrollbar_end_row(&screen)
            .unwrap_or_else(|| panic!("scrollbar ↓ missing at height {height}:\n{screen}"));
        assert!(
            sub_y < down_y,
            "height {height}: the finished sub-agent row ({sub_y}) sits on the \
             transcript area's last row ({down_y}) — the switcher's bottom pad is cut off:\n{screen}"
        );
    }
}

// ---------------------------------------------------------------------------
// Attachments: `@image.png`, and pasting one off the clipboard
// ---------------------------------------------------------------------------

/// A PNG header plus filler — the smallest byte string that sniffs as one.
fn png_bytes(pad: usize) -> Vec<u8> {
    let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
    v.resize(v.len() + pad, 0);
    v
}

/// A clipboard backend answering only what the test programs into it.
fn mock_clipboard(
    caps: hjkl_clipboard::Capabilities,
) -> hjkl_clipboard::backend::mock::MockBackend {
    hjkl_clipboard::backend::mock::MockBackend::new(hjkl_clipboard::BackendKind::Mock, caps)
}

/// The attachments on the last user message the agent actually holds — what
/// went to the model, read off the conversation rather than off the queue.
async fn sent_attachments(h: &Harness) -> Vec<hrdr_tools::Attachment> {
    let a = h.app.agent.lock().await;
    a.messages()
        .iter()
        .rev()
        .find(|m| matches!(m.role, hrdr_agent::MessageRole::User))
        .map(|m| m.attachments.clone())
        .unwrap_or_default()
}

/// **The slice's point.** An `@image.png` typed into the TUI travels to the
/// model as image bytes on the user message — not as text, and not as nothing.
#[tokio::test]
async fn an_at_mentioned_image_is_sent_as_an_attachment() {
    let mut h = Harness::new(vec![MockReply::Text("a screenshot".to_string())]).await;
    let cwd = std::path::PathBuf::from(h.app.current_cwd());
    std::fs::write(cwd.join("shot.png"), png_bytes(64)).unwrap();

    h.submit("what is @shot.png").await;

    let sent = sent_attachments(&h).await;
    assert_eq!(sent.len(), 1, "the image rode along with the message");
    assert_eq!(sent[0].filename(), "shot.png");
    assert_eq!(sent[0].media_type(), hrdr_tools::MediaType::Png);

    // …and the text names it, so the model can say which picture it means.
    let labelled = {
        let a = h.app.agent.lock().await;
        a.messages()
            .iter()
            .rev()
            .find(|m| matches!(m.role, hrdr_agent::MessageRole::User))
            .and_then(|m| m.content.clone())
            .unwrap_or_default()
    };
    assert!(
        labelled.contains("Image 1: `shot.png`"),
        "the label block travels with the bytes: {labelled}"
    );
}

/// The same, when the message is queued as a steer rather than opening a turn:
/// the busy path carries attachments too, or an image typed mid-turn vanishes.
#[tokio::test]
async fn an_image_mentioned_mid_turn_rides_the_steer() {
    let mut h = Harness::new(vec![
        MockReply::Text("first".to_string()),
        MockReply::Text("second".to_string()),
    ])
    .await;
    let cwd = std::path::PathBuf::from(h.app.current_cwd());
    std::fs::write(cwd.join("shot.png"), png_bytes(64)).unwrap();

    // Open a turn, then type a second message while it is still running.
    h.type_str("start");
    h.press(KeyCode::Enter);
    h.type_str("and look at @shot.png");
    h.press(KeyCode::Enter);

    let queued = h
        .app
        .registry
        .take_pending(hrdr_agent::MAIN_KEY)
        .expect("the mid-turn message is on the agent's queue");
    assert_eq!(queued.body.attachments.len(), 1, "queued with its image");
    assert_eq!(queued.body.attachments[0].filename(), "shot.png");
    h.pump().await;
}

/// A message with nothing attached is untouched: no attachments on the wire,
/// no label block bolted onto the text, and the transcript reads as before.
#[tokio::test]
async fn a_message_with_no_attachments_is_unchanged() {
    let mut h = Harness::new(vec![MockReply::Text("hi back".to_string())]).await;
    h.submit("plain hello").await;

    assert!(
        sent_attachments(&h).await.is_empty(),
        "nothing attached to a plain message"
    );
    let sent = {
        let a = h.app.agent.lock().await;
        a.messages()
            .iter()
            .rev()
            .find(|m| matches!(m.role, hrdr_agent::MessageRole::User))
            .and_then(|m| m.content.clone())
            .unwrap_or_default()
    };
    // The stamp the send path already adds is the only thing between what was
    // typed and what was sent — no label block, no attachment chrome.
    assert!(
        sent.ends_with("plain hello") && !sent.contains("Attached files"),
        "the text is what was typed: {sent:?}"
    );
    let screen = h.render();
    assert!(screen.contains("plain hello"), "{screen}");
    assert!(
        !screen.contains("attached"),
        "no attachment chrome anywhere: {screen}"
    );
}

/// A message typed into a **sub-agent's** pane carries its attachments too.
///
/// Worth its own test because the two ways a sub-agent can be given work are not
/// the same path: the model's own `task` / `session_message` carry image or PDF
/// `attachments` validated against the sub-agent's model, while this one — the
/// user typing into a focused pane — goes through `send_to_subagent` and can
/// carry the user's attachments.
#[tokio::test]
async fn an_image_typed_into_a_sub_agent_pane_goes_to_that_sub_agent() {
    let mut h = Harness::new(vec![MockReply::Text("main reply".to_string())]).await;
    let cwd = std::path::PathBuf::from(h.app.current_cwd());
    std::fs::write(cwd.join("shot.png"), png_bytes(64)).unwrap();

    // Registered as already running, so the message is queued as a steer rather
    // than opening a turn — the assertion is about what the send path carries,
    // not about driving a second agent to completion.
    let sub_key = 7_u64;
    let sub_agent = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: sub_key,
        bg_id: None,
        tool_id: Some("call-1".to_string()),
        label: "explore".to_string(),
        model: "haiku".to_string(),
        provider: None,
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: hrdr_agent::AgentUsage::default(),
        events: hrdr_agent::event_log(),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: Some(std::sync::Arc::new(tokio::sync::Mutex::new(sub_agent))),
        mailbox: hrdr_agent::Mailbox::new(),
        running: true,
        compacting: false,
        done: false,
        delivered: false,
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
    });
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(sub_key));

    h.type_str("look at @shot.png");
    h.press(KeyCode::Enter);

    let queued = h
        .app
        .registry
        .take_pending(sub_key)
        .expect("the message reached the sub-agent's queue");
    assert_eq!(
        queued.body.attachments.len(),
        1,
        "the image went to the sub-agent, not to main"
    );
    assert_eq!(queued.body.attachments[0].filename(), "shot.png");
    assert!(
        queued.body.sent.contains("Image 1: `shot.png`"),
        "labelled for the sub-agent's model too: {:?}",
        queued.body.sent
    );
    // And it went *there*: main's queue never saw it.
    assert!(
        h.app.registry.take_pending(hrdr_agent::MAIN_KEY).is_none(),
        "the main agent was not sent the sub-agent's message"
    );
    h.pump().await;
}

/// A sub-agent entry that has **finished** and had its report taken, carrying
/// the `retention` the test needs: the shape a pane is left showing, which
/// `send_prompt` accepts only while a wait is still behind it.
fn finished_subagent_entry(key: u64, retention: hrdr_agent::Retention) -> hrdr_agent::AgentEntry {
    let sub_agent = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    hrdr_agent::AgentEntry {
        key,
        bg_id: Some(1),
        tool_id: Some("call-1".to_string()),
        label: "explore".to_string(),
        model: "haiku".to_string(),
        provider: None,
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: hrdr_agent::AgentUsage::default(),
        events: hrdr_agent::event_log(),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: Some(std::sync::Arc::new(tokio::sync::Mutex::new(sub_agent))),
        mailbox: hrdr_agent::Mailbox::new(),
        running: false,
        compacting: false,
        done: true,
        delivered: true,
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention,
        peer_access: false,
    }
}

/// A sub-agent whose retention window has passed is not steered from its pane.
///
/// The same refusal `session_message` gets: the run that held the finished agent's
/// context has been released, so there is nothing behind the pane to run a turn.
/// The user is told, in the pane they typed into — and told it has been
/// *released*, which is the state that refuses, not merely "finished", which is
/// steerable for a window. What was typed survives the refusal whole: the text and
/// the image pasted onto the composer are both back in the box, to redirect or
/// edit.
#[tokio::test]
async fn a_released_sub_agent_is_not_steered_and_the_draft_comes_back() {
    let mut h = Harness::new(vec![]).await;
    let m = mock_clipboard(hjkl_clipboard::Capabilities::all());
    m.preset_available(
        hjkl_clipboard::Selection::Clipboard,
        Ok(vec![hjkl_clipboard::MimeType::Png]),
    );
    m.preset_get(
        hjkl_clipboard::Selection::Clipboard,
        hjkl_clipboard::MimeType::Png,
        Ok(png_bytes(64)),
    );
    h.app.clipboard = Some(hjkl_clipboard::Clipboard::with_backend(Box::new(m)));

    // Finished, its answer already the main agent's, and its window over: the
    // wait it armed was 90 s and it settled three minutes ago, so no wait is left
    // behind it — the window is what released it, and the refusal quotes it.
    h.app
        .registry
        .set_retention_window(std::time::Duration::from_secs(90));
    let sub_key = 9_u64;
    h.app.registry.register(finished_subagent_entry(
        sub_key,
        hrdr_agent::Retention {
            finished_at: Some(
                std::time::SystemTime::now()
                    .checked_sub(std::time::Duration::from_secs(180))
                    .expect("the clock is after 1970"),
            ),
            armed_window: Some(std::time::Duration::from_secs(90)),
            ..Default::default()
        },
    ));
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(sub_key));

    h.type_str("one more thing");
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1, "the composer holds it");
    h.press(KeyCode::Enter);

    assert!(
        h.app.registry.take_pending(sub_key).is_none(),
        "nothing was handed to a released sub-agent"
    );
    assert!(
        !h.app
            .registry
            .with(|v| v.iter().any(|e| e.key == sub_key && e.running)),
        "and no fresh turn was started on it"
    );
    assert_eq!(
        h.app.toasts.last_body(),
        Some(
            "that sub-agent has finished and been released — a finished sub-agent is steerable \
             only for its retention window (1m 30s) after its report. Send it to the main agent \
             instead"
        ),
        "the user is told it is released, and quoted the window that released it"
    );
    assert_eq!(
        h.app.panes.active(),
        hrdr_app::PaneId(sub_key),
        "still on its pane: a released run is kept until the prune that drops it"
    );
    assert_eq!(
        h.app.editor.content().trim(),
        "one more thing",
        "the text is back in the box"
    );
    assert_eq!(h.app.pending_attachments.len(), 1, "and so is the image");
    assert_eq!(h.app.pending_attachments[0].filename(), "pasted-1.png");
}

/// A run cancelled **mid-turn** is released too, but its report was discarded
/// rather than delivered — the pane must not send the user looking for an answer
/// that finished and handed one over. The refusal reads the cancel off the
/// registry entry, which is what still knows once the background row is pruned.
#[tokio::test]
async fn a_cancelled_subagent_followup_refusal_says_its_report_was_discarded() {
    let mut h = Harness::new(vec![]).await;

    let sub_key = 9_u64;
    // Cancelled mid-turn: the stretch that was running produced no report.
    h.app.registry.register(finished_subagent_entry(
        sub_key,
        hrdr_agent::Retention {
            cancelled: true,
            ..Default::default()
        },
    ));
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(sub_key));

    h.type_str("one more thing");
    h.press(KeyCode::Enter);

    assert!(
        h.app.registry.take_pending(sub_key).is_none(),
        "nothing was handed to a cancelled sub-agent"
    );
    assert_eq!(
        h.app.toasts.last_body(),
        Some(
            "that sub-agent's run was cancelled and is no longer retained — its report was \
             discarded, so there is nothing to steer. Send it to the main agent instead"
        ),
        "the user is told the report was discarded, not that one arrived"
    );
    assert_eq!(
        h.app.editor.content().trim(),
        "one more thing",
        "the text is back in the box"
    );
}

/// A run whose turn **failed** settles with no wait left behind it and its
/// finish stamped, so the next prompt is refused — but not for a window: it had
/// no wait to hold one. The toast says the turn failed rather than quoting a
/// retention window the run was never steerable in.
#[tokio::test]
async fn a_failed_turn_steer_refusal_names_the_turn_not_a_window() {
    let mut h = Harness::new(vec![]).await;

    let sub_key = 9_u64;
    // Finished with no wait behind it: the failed-turn shape `spawn_background`
    // leaves, which a settle would have kept a wait on for the window.
    h.app.registry.register(finished_subagent_entry(
        sub_key,
        hrdr_agent::Retention {
            finished_at: Some(std::time::SystemTime::now()),
            ..Default::default()
        },
    ));
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(sub_key));

    h.type_str("one more thing");
    h.press(KeyCode::Enter);

    assert!(
        h.app.registry.take_pending(sub_key).is_none(),
        "nothing was handed to a run with no turn behind it"
    );
    assert_ne!(
        h.app.registry.retention_window(),
        std::time::Duration::MAX,
        "a finite window is in force here — the refusal still must not cite it"
    );
    assert_eq!(
        h.app.toasts.last_body(),
        Some(
            "that sub-agent has finished with nothing left to steer: its turn failed, or a \
             cancel took the wait it had, so no further prompt can reach it. Send it to the main \
             agent instead"
        ),
        "the toast tells the user what ended the run, not a window it never sat in"
    );
    assert_eq!(
        h.app.editor.content().trim(),
        "one more thing",
        "the text is back in the box"
    );
}

/// Under the never-release sentinel a refused prompt has no window to blame and
/// none to quote: the toast says a finished sub-agent is steerable only while
/// its own turn is still waiting, which is the state this one is missing.
#[tokio::test]
async fn a_never_release_refusal_quotes_no_window() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .registry
        .set_retention_window(std::time::Duration::MAX);

    let sub_key = 9_u64;
    h.app
        .registry
        .register(finished_subagent_entry(sub_key, Default::default()));
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(sub_key));

    h.type_str("one more thing");
    h.press(KeyCode::Enter);

    assert!(
        h.app.registry.take_pending(sub_key).is_none(),
        "nothing was handed to a run with no turn behind it"
    );
    assert_eq!(
        h.app.toasts.last_body(),
        Some(
            "that sub-agent has finished and been released — a finished sub-agent is steerable \
             only while its own turn is still waiting for a prompt. Send it to the main agent \
             instead"
        ),
        "the sentinel has no window to quote, and the toast does not invent one"
    );
    assert_eq!(
        h.app.editor.content().trim(),
        "one more thing",
        "the text is back in the box"
    );
}

/// **Slice 2 from the pane's side.** A sub-agent that has finished but is still
/// inside its retention window takes a message typed into its pane: the same
/// `send_prompt` rule `session_message` gets, and the message goes to *that* agent's
/// queue, where its waiting run drains it as another turn.
#[tokio::test]
async fn a_finished_sub_agent_inside_its_window_is_steered_from_its_pane() {
    let mut h = Harness::new(vec![]).await;

    let sub_key = 9_u64;
    // Finished just now, and its run is still waiting for one more prompt.
    h.app.registry.register(finished_subagent_entry(
        sub_key,
        hrdr_agent::Retention {
            finished_at: Some(std::time::SystemTime::now()),
            linger: Some(std::sync::Arc::new(tokio::sync::Notify::new())),
            ..Default::default()
        },
    ));
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(sub_key));

    h.type_str("one more thing");
    h.press(KeyCode::Enter);

    let queued = h
        .app
        .registry
        .take_pending(sub_key)
        .expect("the message reached the retained sub-agent's queue");
    assert_eq!(queued.body.sent, "one more thing");
    assert!(
        h.app.registry.take_pending(hrdr_agent::MAIN_KEY).is_none(),
        "the main agent was not sent the sub-agent's message"
    );
    assert_eq!(
        h.app.toasts.last_body(),
        None,
        "nothing was refused, so nothing was said about it"
    );
    h.pump().await;
}

// ---------------------------------------------------------------------------
// Sub-agent lifecycle: a run that outlived the process comes back as a row
// ---------------------------------------------------------------------------

/// **The slice's point.** A session saved with two delegated runs — one whose
/// transcript is still on disk, one whose pointer dangles — comes back with both
/// rows: the first opens onto its saved history, the second says the transcript is
/// gone. Neither is re-delivered as a completion, because neither was ever owed to
/// a main agent that has already read the answer.
#[tokio::test]
async fn a_resumed_session_restores_subagent_rows_and_their_transcripts() {
    let _data_home = isolated_data_home();

    let mut a = Harness::new(vec![MockReply::Text("ready".to_string())]).await;
    a.submit("hello").await;
    a.save_drain().await;
    let id = a
        .app
        .state()
        .id
        .clone()
        .expect("the turn autosaved a session");
    let cwd = a.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &id);
    a.app.active_lock = None;

    // The run whose saved state survives. Its `.jsonl` is the event trail every
    // session keeps; `Session::load_path` folds it back into a transcript.
    let dir = hrdr_app::child_transcript_dir(&cwd, &id);
    std::fs::create_dir_all(&dir).unwrap();
    let stem = "000-explore";
    std::fs::write(
        dir.join(format!("{stem}.jsonl")),
        concat!(
            r#"{"t":"start","model":"model","label":"explore","prompt":"audit the auth module"}"#,
            "\n",
            r#"{"t":"text","chunk":"the token leak is in auth.rs:42"}"#,
            "\n",
        ),
    )
    .unwrap();
    // The run's settled state snapshot: a real session file, which is what a
    // restore loads (its transcript folds from the `.jsonl` beside it).
    hrdr_app::Session::new(hrdr_app::SessionState {
        name: "explore".to_string(),
        ..Default::default()
    })
    .save_to_path(&dir.join(format!("{stem}.json")), true)
    .unwrap();

    let run = hrdr_agent::PersistedSubagentRun {
        spawn_bg_id: 3,
        label: "explore".to_string(),
        transcript_dir: dir.clone(),
        transcript_stem: stem.to_string(),
        snapshot: Some(dir.join(format!("{stem}.json"))),
        model: "local://model".parse().expect("a valid identity"),
        base_url: "http://local/v1".to_string(),
        cwd: std::path::PathBuf::from(&cwd),
        read_only: true,
        allowed_tools: Some(vec!["read".to_string()]),
        sandbox: hrdr_tools::SandboxMode::Read,
        unix_style_paths: true,
        finished_at: Some(std::time::SystemTime::now()),
    };
    // Retention purged this one — or the run died before it settled. The pointer is
    // in the session file either way.
    let gone = hrdr_agent::PersistedSubagentRun {
        spawn_bg_id: 4,
        label: "gone".to_string(),
        transcript_stem: "001-gone".to_string(),
        snapshot: Some(dir.join("001-gone.json")),
        ..run.clone()
    };

    let mut session = hrdr_app::Session::load_path(&path, true).unwrap();
    let saved_messages = session.state.messages.len();
    session.state.subagent_runs = vec![run, gone];
    session.save_to_path(&path, true).unwrap();

    let mut b = Harness::new(vec![]).await;
    b.app.resume_locked_path(id.clone(), &path);
    b.app.sync_panes();

    let rows: Vec<String> = b
        .app
        .panes
        .subs()
        .iter()
        .map(|p| p.title().to_string())
        .collect();
    assert_eq!(
        rows,
        vec!["explore".to_string(), "gone".to_string()],
        "both runs come back as rows — a dangling pointer is not a missing run"
    );

    // The healthy row opens onto the history it left, not an empty pane.
    let healthy = b.app.panes.subs()[0].id.key();
    b.app.focus_pane(hrdr_app::PaneId(healthy));
    let screen = b.render();
    assert!(
        screen.contains("the token leak is in auth.rs:42"),
        "the saved transcript is what the pane shows:\n{screen}"
    );

    // The dangling one says so, rather than rendering blank.
    let gone_key = b.app.panes.subs()[1].id.key();
    b.app.focus_pane(hrdr_app::PaneId(gone_key));
    let screen = b.render();
    assert!(
        screen.contains("transcript gone"),
        "a row whose transcript is gone says so:\n{screen}"
    );

    // Neither is delivered as a new completion: the main transcript mentions no
    // finished task, and the main agent's history gained no result.
    let texts: Vec<String> = b
        .app
        .panes
        .main()
        .transcript()
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::User(t)
            | EntryKind::Assistant(t)
            | EntryKind::System(t)
            | EntryKind::Notice(t)
            | EntryKind::Stats(t)
            | EntryKind::Diff(t) => Some(t.clone()),
            EntryKind::Reasoning { text, .. } => Some(text.clone()),
            EntryKind::Tool { result, .. } => Some(result.clone()),
            EntryKind::Header => None,
        })
        .collect();
    assert!(
        texts
            .iter()
            .all(|t| !t.contains("finished") && !t.contains("will not report back")),
        "a restored run is history, not a completion: {texts:?}"
    );
    assert!(
        b.app.state().active_background_tasks.is_empty(),
        "and it is not queued as dead background work either"
    );
    assert_eq!(
        b.app.agent.lock().await.messages().len(),
        saved_messages,
        "no sub-agent report was injected into the main agent's history"
    );
}

/// A session that delegated nothing gets no rows: a resume must not invent one, and
/// the switcher stays down.
#[tokio::test]
async fn a_resumed_session_with_no_subagent_runs_shows_no_rows() {
    let _data_home = isolated_data_home();

    let mut a = Harness::new(vec![MockReply::Text("ready".to_string())]).await;
    a.submit("hello").await;
    a.save_drain().await;
    let id = a
        .app
        .state()
        .id
        .clone()
        .expect("the turn autosaved a session");
    let cwd = a.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &id);
    a.app.active_lock = None;

    let mut b = Harness::new(vec![]).await;
    b.app.resume_locked_path(id, &path);
    b.app.sync_panes();

    assert!(
        b.app.panes.subs().is_empty(),
        "nothing was delegated, so there is nothing to restore"
    );
    assert!(
        !b.app.panes.show_switcher(),
        "and no agent list for a list of one"
    );
    assert!(
        b.app
            .registry
            .with(|v| v.iter().all(|e| e.key == hrdr_agent::MAIN_KEY)),
        "the registry holds only the session's own agent"
    );
}

/// A restored row is history, not an agent. Every conversation-scoped command
/// refuses on it and says so — none of them may act on the session's own
/// conversation instead — and typing into the pane hands the message back rather
/// than sending it somewhere else.
#[tokio::test]
async fn conversation_commands_are_refused_on_a_restored_row() {
    let mut h = Harness::new(vec![MockReply::Text("ready".to_string())]).await;
    h.submit("hello").await;
    let main_messages = h.app.agent.lock().await.messages().len();
    let main_model = h.app.state().model.clone();

    let key = h
        .app
        .registry
        .register_restored_run(
            hrdr_agent::PersistedSubagentRun {
                label: "explore".to_string(),
                ..Default::default()
            },
            vec![hrdr_agent::Entry::assistant(
                "the token leak is in auth.rs:42",
            )],
            hrdr_agent::AgentUsage::default(),
        )
        .expect("a run this process never spawned restores");
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(key));

    // `/compact` starts no pass, queues none, and records no turn on the row.
    h.submit("/compact").await;
    assert!(h.app.turn_handle.is_none(), "no compaction was started");
    assert_eq!(h.app.queued_commands(), 0, "none was queued");
    assert_eq!(h.app.toasts.last_body(), Some(hrdr_app::VIEW_ONLY_PANE_MSG));

    // `/model` opens no picker — its pick would switch the session's agent.
    h.submit("/model").await;
    assert!(h.app.model_selector.is_none(), "no model picker opened");
    assert_eq!(h.app.toasts.last_body(), Some(hrdr_app::VIEW_ONLY_PANE_MSG));

    // `/tools` describes no tool set at all.
    h.submit("/tools").await;
    assert!(h.app.popup.is_none(), "no tool list popup");
    assert_eq!(h.app.toasts.last_body(), Some(hrdr_app::VIEW_ONLY_PANE_MSG));

    // Typing goes nowhere, and the words stay in the composer.
    h.type_str("one more thing");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.editor.content(), "one more thing");
    assert_eq!(h.app.toasts.last_body(), Some(hrdr_app::VIEW_ONLY_PANE_MSG));

    // The main conversation is exactly where it was.
    assert_eq!(h.app.agent.lock().await.messages().len(), main_messages);
    assert_eq!(h.app.state().model, main_model);
}

/// The same session adopted again — the run list unchanged — shows the same rows,
/// not two of each: a restore clears the rows of the session just left, and the
/// registry refuses a pointer naming a run it still has live.
#[tokio::test]
async fn restoring_the_same_run_list_twice_does_not_duplicate_rows() {
    let _data_home = isolated_data_home();

    let mut a = Harness::new(vec![MockReply::Text("ready".to_string())]).await;
    a.submit("hello").await;
    a.save_drain().await;
    let id = a
        .app
        .state()
        .id
        .clone()
        .expect("the turn autosaved a session");
    let cwd = a.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &id);
    a.app.active_lock = None;

    // A run that crashed mid-run: its `.jsonl` is there, its snapshot never was.
    let dir = hrdr_app::child_transcript_dir(&cwd, &id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("000-explore.jsonl"),
        concat!(
            r#"{"t":"start","model":"model","label":"explore","prompt":"audit the auth module"}"#,
            "\n",
            r#"{"t":"text","chunk":"the token leak is in auth.rs:42"}"#,
            "\n",
        ),
    )
    .unwrap();
    let run = hrdr_agent::PersistedSubagentRun {
        label: "explore".to_string(),
        transcript_dir: dir,
        transcript_stem: "000-explore".to_string(),
        ..Default::default()
    };
    let mut session = hrdr_app::Session::load_path(&path, true).unwrap();
    session.state.subagent_runs = vec![run];
    session.save_to_path(&path, true).unwrap();

    let mut b = Harness::new(vec![]).await;
    b.app.resume_locked_path(id.clone(), &path);
    b.app.sync_panes();
    let titles = |app: &App| -> Vec<String> {
        app.panes
            .subs()
            .iter()
            .map(|p| p.title().to_string())
            .collect()
    };
    assert_eq!(
        titles(&b.app),
        vec!["explore".to_string()],
        "the resumed run comes back once"
    );

    // The adopt runs again on an unchanged run list.
    b.app.restore_subagent_rows();
    b.app.sync_panes();
    assert_eq!(
        titles(&b.app),
        vec!["explore".to_string()],
        "an unchanged run list restores the same one row"
    );
    assert_eq!(
        b.app.registry.len(),
        2,
        "the session's agent and one restored run — nothing else"
    );
}

/// Ctrl+] with an image on the clipboard attaches it to the message being
/// written, and the composer says so.
#[tokio::test]
async fn pasting_an_image_attaches_it_and_the_composer_shows_it() {
    let mut h = Harness::new(vec![MockReply::Text("that's a cat".to_string())]).await;
    let m = mock_clipboard(hjkl_clipboard::Capabilities::all());
    m.preset_available(
        hjkl_clipboard::Selection::Clipboard,
        Ok(vec![hjkl_clipboard::MimeType::Png]),
    );
    m.preset_get(
        hjkl_clipboard::Selection::Clipboard,
        hjkl_clipboard::MimeType::Png,
        Ok(png_bytes(3000)),
    );
    h.app.clipboard = Some(hjkl_clipboard::Clipboard::with_backend(Box::new(m)));

    h.type_str("what is this");
    h.ctrl(']');

    assert_eq!(h.app.pending_attachments.len(), 1, "held by the composer");
    assert_eq!(h.app.pending_attachments[0].filename(), "pasted-1.png");
    let screen = h.render();
    assert!(
        screen.contains("attached pasted-1.png (image/png,"),
        "the composer names what it is holding:\n{screen}"
    );

    // Sending hands it over: the model gets the bytes, the transcript gets a row.
    h.press(KeyCode::Enter);
    h.pump().await;
    assert!(
        h.app.pending_attachments.is_empty(),
        "the composer let go of it"
    );
    let sent = sent_attachments(&h).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].filename(), "pasted-1.png");
    // Immediately above the message it belongs to, naming the file and its size.
    let kinds: Vec<&EntryKind> = h.app.transcript().iter().map(|e| &e.kind).collect();
    let at = kinds
        .iter()
        .position(|k| matches!(k, EntryKind::Notice(t) if t == "attached pasted-1.png (image/png, 2.9 KB)"))
        .unwrap_or_else(|| panic!("no attachment row in the transcript: {kinds:?}"));
    assert!(
        matches!(kinds[at + 1], EntryKind::User(t) if t == "what is this"),
        "the row sits with the message it belongs to: {kinds:?}"
    );
}

/// A file copied in a file manager reaches the clipboard as a `text/uri-list`,
/// not as bytes — the common case on Linux — and pastes as that file.
#[tokio::test]
async fn pasting_a_copied_file_uri_attaches_the_file_it_names() {
    let mut h = Harness::new(vec![]).await;
    let shot = std::path::PathBuf::from(h.app.current_cwd()).join("copied.png");
    std::fs::write(&shot, png_bytes(64)).unwrap();

    // Spell the uri-list the way this platform spells it.
    let writer = mock_clipboard(hjkl_clipboard::Capabilities::all());
    let handle = writer.handle();
    hjkl_clipboard::Clipboard::with_backend(Box::new(writer))
        .set_uri_list(
            hjkl_clipboard::Selection::Clipboard,
            &[hjkl_clipboard::Uri::File(shot)],
        )
        .unwrap();
    let uri_bytes = handle.set_calls()[0].bytes.clone();

    let m = mock_clipboard(hjkl_clipboard::Capabilities::all());
    m.preset_available(
        hjkl_clipboard::Selection::Clipboard,
        Ok(vec![hjkl_clipboard::MimeType::UriList]),
    );
    m.preset_get(
        hjkl_clipboard::Selection::Clipboard,
        hjkl_clipboard::MimeType::UriList,
        Ok(uri_bytes),
    );
    h.app.clipboard = Some(hjkl_clipboard::Clipboard::with_backend(Box::new(m)));

    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1);
    assert_eq!(
        h.app.pending_attachments[0].filename(),
        "copied.png",
        "named for the file, not for the paste serial"
    );
}

/// Text on the clipboard pastes as text, exactly as it did before images
/// existed — nothing is attached and the editor gets the characters.
#[tokio::test]
async fn pasting_text_is_untouched() {
    let mut h = Harness::new(vec![]).await;
    let m = mock_clipboard(hjkl_clipboard::Capabilities::all());
    m.preset_available(
        hjkl_clipboard::Selection::Clipboard,
        Ok(vec![hjkl_clipboard::MimeType::Text]),
    );
    m.preset_get(
        hjkl_clipboard::Selection::Clipboard,
        hjkl_clipboard::MimeType::Text,
        Ok(b"pasted words".to_vec()),
    );
    h.app.clipboard = Some(hjkl_clipboard::Clipboard::with_backend(Box::new(m)));

    h.ctrl(']');
    assert!(
        h.app.pending_attachments.is_empty(),
        "text is not an attachment"
    );
    assert!(
        h.app.editor.content().contains("pasted words"),
        "it went into the box: {:?}",
        h.app.editor.content()
    );
    let screen = h.render();
    assert!(screen.contains("pasted 12 chars"), "{screen}");
}

/// Every way a paste can fail to produce an attachment says so, and none of
/// them attaches anything or panics.
#[tokio::test]
async fn a_paste_that_cannot_attach_says_why() {
    use hjkl_clipboard::{Capabilities, Clipboard, MimeType, Selection};

    // No clipboard at all.
    let mut h = Harness::new(vec![]).await;
    h.app.clipboard = None;
    h.ctrl(']');
    assert!(h.app.pending_attachments.is_empty());
    assert!(h.render().contains("clipboard unavailable"));

    // An image-capable clipboard holding nothing.
    let mut h = Harness::new(vec![]).await;
    let m = mock_clipboard(Capabilities::all());
    m.preset_get(Selection::Clipboard, MimeType::Text, Ok(Vec::new()));
    h.app.clipboard = Some(Clipboard::with_backend(Box::new(m)));
    h.ctrl(']');
    assert!(h.app.pending_attachments.is_empty());
    assert!(h.render().contains("clipboard is empty"));

    // An image type hrdr cannot attach.
    let mut h = Harness::new(vec![]).await;
    let bmp = MimeType::Custom("image/bmp".to_string());
    let m = mock_clipboard(Capabilities::all());
    m.preset_available(Selection::Clipboard, Ok(vec![bmp.clone()]));
    m.preset_get(
        Selection::Clipboard,
        bmp,
        Ok(b"BM\x00\x00\x00\x00".to_vec()),
    );
    h.app.clipboard = Some(Clipboard::with_backend(Box::new(m)));
    h.ctrl(']');
    assert!(h.app.pending_attachments.is_empty());
    let screen = h.render();
    assert!(screen.contains("PNG, JPEG"), "{screen}");

    // A backend with no IMAGE capability (OSC 52 over ssh, say).
    let mut h = Harness::new(vec![]).await;
    let m = mock_clipboard(Capabilities::READ | Capabilities::WRITE);
    m.preset_get(Selection::Clipboard, MimeType::Text, Ok(Vec::new()));
    h.app.clipboard = Some(Clipboard::with_backend(Box::new(m)));
    h.ctrl(']');
    assert!(h.app.pending_attachments.is_empty());
    let screen = h.render();
    assert!(screen.contains("can't read images"), "{screen}");
}

/// Ctrl+C on a message with a pasted image discards the image with the text:
/// nothing is left holding the bytes, and the next message carries none.
#[tokio::test]
async fn cancelling_a_message_drops_its_pending_attachment() {
    let mut h = Harness::new(vec![MockReply::Text("ok".to_string())]).await;
    let m = mock_clipboard(hjkl_clipboard::Capabilities::all());
    m.preset_available(
        hjkl_clipboard::Selection::Clipboard,
        Ok(vec![hjkl_clipboard::MimeType::Png]),
    );
    m.preset_get(
        hjkl_clipboard::Selection::Clipboard,
        hjkl_clipboard::MimeType::Png,
        Ok(png_bytes(64)),
    );
    h.app.clipboard = Some(hjkl_clipboard::Clipboard::with_backend(Box::new(m)));

    h.type_str("what is this");
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1);

    h.ctrl('c');
    assert!(
        h.app.pending_attachments.is_empty(),
        "the bytes went with the draft"
    );
    assert!(h.app.editor.content().trim().is_empty());
    let screen = h.render();
    assert!(
        !screen.contains("attached pasted-1.png"),
        "and the composer stopped claiming to hold one:\n{screen}"
    );

    // The next message is a plain one.
    h.submit("never mind").await;
    assert!(sent_attachments(&h).await.is_empty());
}

/// Ctrl+C on an *empty* box with an image pending clears the image rather than
/// arming the quit: a composer holding a picture is not an empty composer.
#[tokio::test]
async fn ctrl_c_with_only_an_attachment_pending_clears_it_instead_of_arming_quit() {
    let mut h = Harness::new(vec![]).await;
    let m = mock_clipboard(hjkl_clipboard::Capabilities::all());
    m.preset_available(
        hjkl_clipboard::Selection::Clipboard,
        Ok(vec![hjkl_clipboard::MimeType::Png]),
    );
    m.preset_get(
        hjkl_clipboard::Selection::Clipboard,
        hjkl_clipboard::MimeType::Png,
        Ok(png_bytes(64)),
    );
    h.app.clipboard = Some(hjkl_clipboard::Clipboard::with_backend(Box::new(m)));

    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1);
    h.ctrl('c');
    assert!(h.app.pending_attachments.is_empty());
    assert!(!h.app.quit_armed, "the quit offer was not armed");
    assert!(!h.app.should_quit);
}

#[cfg(windows)]
#[test]
fn frontend_tool_registration_excludes_restricted_agents() {
    let root = tempfile::tempdir().unwrap();
    let agent_with = |mutate: fn(&mut AgentConfig)| {
        let mut config = AgentConfig {
            cwd: root.path().to_path_buf(),
            sandbox: hrdr_tools::SandboxMode::None,
            ..Default::default()
        };
        mutate(&mut config);
        hrdr_agent::Agent::new(config).unwrap()
    };
    let install =
        |agent: &mut hrdr_agent::Agent| agent.register_tool(Arc::new(hrdr_tools::ReadTool));

    assert!(install(&mut agent_with(|_| {})));
    assert!(!install(&mut agent_with(|config| {
        config.sandbox = hrdr_tools::SandboxMode::Jail;
        config.read_only = true;
    })));
    assert!(!install(&mut agent_with(|config| config.read_only = true)));
    assert!(!install(&mut agent_with(|config| {
        config.allowed_tools = Some(vec!["shell".to_string()]);
    })));
    assert!(!install(&mut agent_with(|config| config.delegated = true)));
}

/// A rename the model asked for lands on the next turn save — unless the user
/// set the name, in which case it is pinned.
#[tokio::test]
async fn a_pending_agent_rename_applies_only_to_an_auto_named_session() {
    let mut h = Harness::new(vec![]).await;
    h.app.state_mut().name = "first message".into();
    h.app.state_mut().named_by_user = false;
    h.app.session_name.lock().unwrap().pending = Some("release checks".into());
    h.app
        .sync_and_enqueue_turn_save(vec![], "/tmp/x".into(), None);
    assert_eq!(h.app.state().name, "release checks");

    h.app.state_mut().name = "mine".into();
    h.app.state_mut().named_by_user = true;
    h.app.session_name.lock().unwrap().pending = Some("theirs".into());
    h.app
        .sync_and_enqueue_turn_save(vec![], "/tmp/x".into(), None);
    assert_eq!(h.app.state().name, "mine");
}

/// The main agent is actually given the tool, and a resumed user-named session
/// arrives with the tool's pin already set (the startup auto-resume path, not
/// just `/resume`).
#[tokio::test]
async fn the_rename_tool_is_registered_and_a_resumed_pin_follows_it() {
    let mut h = Harness::new(vec![]).await;
    {
        let agent = h.app.agent.try_lock().unwrap();
        assert!(
            agent
                .tools()
                .iter()
                .any(|(name, _)| name == "session_rename"),
            "the interactive main agent must hold the tool"
        );
    }

    let mut state = h.app.state().clone();
    state.name = "mine".into();
    state.named_by_user = true;
    // A rename requested for the session we are leaving must not survive the
    // adoption and land on the resumed one.
    h.app.session_name.lock().unwrap().pending = Some("stale".into());
    let generation = h.app.session_name.lock().unwrap().generation;
    h.app.auto_resume_state(state, "resumed".into());
    {
        let cell = h.app.session_name.lock().unwrap();
        assert!(
            cell.named_by_user,
            "a resumed user-named session pins the tool"
        );
        assert!(cell.pending.is_none(), "a stale rename does not carry over");
        assert!(
            cell.generation > generation,
            "adopting a session bumps the generation a deferred reset captured"
        );
    }

    // The other direction: a resumed auto-named session unpins it.
    let mut state = h.app.state().clone();
    state.name = "auto".into();
    state.named_by_user = false;
    h.app.auto_resume_state(state, "auto".into());
    assert!(!h.app.session_name.lock().unwrap().named_by_user);
}

/// `/clear` starts an auto-named session again, so the pin it inherited must go
/// with the session it belonged to.
#[tokio::test]
async fn clear_unpins_the_session_name() {
    let mut h = Harness::new(vec![]).await;
    h.app.state_mut().named_by_user = true;
    {
        let mut cell = h.app.session_name.lock().unwrap();
        cell.named_by_user = true;
        cell.pending = Some("stale".into());
    }

    h.app.clear_all();

    assert!(!h.app.state().named_by_user);
    let cell = h.app.session_name.lock().unwrap();
    assert!(!cell.named_by_user);
    assert!(
        cell.pending.is_none(),
        "a stale rename is cleared with the session"
    );
}

/// A `/clear` whose reset runs later (the spawned branch) must not unpin a name
/// set in between, nor drop the rename that came with it.
#[tokio::test]
async fn a_deferred_clear_reset_does_not_unpin_a_newer_name() {
    let mut h = Harness::new(vec![]).await;
    // Observable proof that the spawned clear ran: it clears this history.
    assert!(
        h.app
            .with_agent(|a| a.set_messages(vec![hrdr_agent::Message::user("seed")]))
            .is_some(),
        "the seed must land, or the clear has nothing observable to remove"
    );

    // Hold the agent lock so `clear_all` takes its spawned branch.
    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app.clear_all();

    // The name lands while the reset is still waiting for the lock.
    {
        let mut cell = h.app.session_name.lock().unwrap();
        cell.named_by_user = true;
        cell.pending = Some("kept".into());
        cell.generation = cell.generation.wrapping_add(1);
    }

    drop(guard);
    // Wait for the spawned task to acquire the lock and run its (skipped)
    // reset, rather than sleeping for a fixed time.
    let mut cleared = false;
    for _ in 0..400 {
        if h.app
            .agent
            .try_lock()
            .map(|a| {
                !a.messages()
                    .iter()
                    .any(|m| m.role == hrdr_agent::MessageRole::User)
            })
            .unwrap_or(false)
        {
            cleared = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(cleared, "the spawned clear did run");

    let cell = h.app.session_name.lock().unwrap();
    assert!(
        cell.named_by_user,
        "a deferred reset must not unpin a newer name"
    );
    assert_eq!(cell.pending.as_deref(), Some("kept"));
}

/// The other half of the interlock: with nothing pinned in between, the
/// deferred `/clear` reset does unpin the old name.
#[tokio::test]
async fn a_deferred_clear_reset_unpins_when_nothing_changed() {
    let mut h = Harness::new(vec![]).await;
    {
        let mut cell = h.app.session_name.lock().unwrap();
        cell.named_by_user = true;
        cell.pending = Some("stale".into());
    }

    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app.clear_all();
    drop(guard);

    let mut unpinned = false;
    for _ in 0..400 {
        let done = {
            let cell = h.app.session_name.lock().unwrap();
            !cell.named_by_user && cell.pending.is_none()
        };
        if done {
            unpinned = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        unpinned,
        "the deferred reset must unpin an unchanged name and drop its pending rename"
    );
}

// ---------------------------------------------------------------------------
// Background command panel (slice 1)
// ---------------------------------------------------------------------------

/// Put one running detached command into the app's registry — the state the
/// `shell` tool leaves right after `background: true`.
fn push_background_command(h: &mut Harness, id: u64, label: &str, log: &str) {
    h.app
        .background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id,
            kind: hrdr_tools::BackgroundKind::Command,
            command_type: hrdr_tools::ShellCommandType::Normal,
            label: label.to_string(),
            log: log.to_string(),
            ..Default::default()
        });
}

/// A running command gets a panel row (label, marker, last log line) and the
/// status-bar count, both clickable. With nothing in the registry neither the
/// row nor the count renders — no dead click targets.
#[tokio::test]
async fn a_running_background_command_shows_a_panel_row_and_status_count() {
    let mut h = Harness::native().await;

    let empty = h.render();
    assert!(
        !empty.contains("#41"),
        "no command row with an empty registry: {empty}"
    );
    assert!(
        !empty.contains(" bg 1 "),
        "no running count with an empty registry: {empty}"
    );
    assert!(
        h.app.background_button.is_none(),
        "no status hit rect without a count"
    );
    assert!(
        !h.app
            .row_hits
            .iter()
            .any(|(_, hit)| matches!(hit, crate::ui::RowHit::Background(_, _))),
        "no background row hits with an empty registry"
    );

    push_background_command(
        &mut h,
        41,
        "shell: cargo test --workspace",
        "Compiling hrdr-tui\nstreaming line\n",
    );
    let screen = h.render_h(50);
    assert!(
        screen.contains("#41 shell: cargo test --workspace"),
        "the panel row shows the command: {screen}"
    );
    assert!(
        screen.contains("streaming line"),
        "the panel row shows the log's last line: {screen}"
    );
    assert!(
        screen.contains(" bg 1 "),
        "the status bar counts the running command: {screen}"
    );
    assert!(
        h.app.background_button.is_some(),
        "the count publishes a click rect"
    );
}

/// Clicking the panel row opens that command's detail popup with its log; the
/// status-bar count opens the snapshot list.
#[tokio::test]
async fn clicking_a_background_row_or_the_count_opens_its_snapshot() {
    let mut h = Harness::native().await;
    push_background_command(&mut h, 42, "watch: cargo watch -x test", "watching\n");
    h.app
        .background_tasks
        .lock()
        .unwrap()
        .iter_mut()
        .for_each(|task| task.log.push_str("tail of the log\n"));
    h.render_h(50);

    let (row, _) = h
        .app
        .row_hits
        .iter()
        .find(|(_, hit)| matches!(hit, crate::ui::RowHit::Background(42, None)))
        .cloned()
        .expect("the command's row is a click target");
    click_at(&mut h.app, row.x + 2, row.y);
    let popup = h.app.popup.as_ref().expect("the detail popup opened");
    assert!(
        popup.text.contains("tail of the log"),
        "the popup shows the command's log: {}",
        popup.text
    );
    assert!(
        popup.text.contains("#42 (normal)"),
        "the popup names the command: {}",
        popup.text
    );
    h.press(KeyCode::Esc);

    let count = h
        .app
        .background_button
        .expect("the running count is a click target");
    click_at(&mut h.app, count.x, count.y);
    let popup = h.app.popup.as_ref().expect("the list popup opened");
    assert!(
        popup
            .text
            .contains("#42 watch: cargo watch -x test — running"),
        "the list names every command: {}",
        popup.text
    );
}

/// `/background` is a frontend command, not a model turn: bare lists the
/// commands, an id opens one's detail, and an unknown id says so without a popup
/// or a request.
#[tokio::test]
async fn slash_background_lists_and_opens_a_command() {
    let mut h = Harness::new(vec![]).await;

    // Empty registry: an info line, not an empty popup.
    h.submit("/background").await;
    assert!(h.app.popup.is_none(), "nothing to list opens no popup");
    assert_eq!(
        h.app.toasts.last_body(),
        Some("no background commands"),
        "the empty list says so"
    );
    assert_eq!(
        h._mock.request_count(),
        0,
        "/background is not a model turn"
    );

    push_background_command(&mut h, 7, "shell: sleep 30", "started\n");
    h.submit("/background").await;
    let popup = h.app.popup.as_ref().expect("the list popup opened");
    assert!(
        popup.text.contains("#7 shell: sleep 30 — running"),
        "{}",
        popup.text
    );
    h.press(KeyCode::Esc);

    h.submit("/background #7").await;
    let popup = h.app.popup.as_ref().expect("the detail popup opened");
    assert!(popup.text.contains("started"), "{}", popup.text);
    h.press(KeyCode::Esc);

    h.submit("/background 999").await;
    assert!(
        h.app.popup.is_none(),
        "an unknown id is an info line, not a popup"
    );
    assert_eq!(
        h.app.toasts.last_body(),
        Some("no background command '999'"),
        "the unknown id says which one"
    );
    assert_eq!(h._mock.request_count(), 0);
}

/// A panel row can outlive its command: it finished, was delivered and was
/// pruned between the frame that drew the row and the click. The click says so
/// rather than opening a popup with nothing in it.
#[tokio::test]
async fn clicking_a_row_whose_command_vanished_says_so() {
    let mut h = Harness::new(vec![]).await;
    push_background_command(&mut h, 42, "shell: sleep 30", "");
    h.render_h(50);
    let (row, _) = h
        .app
        .row_hits
        .iter()
        .find(|(_, hit)| matches!(hit, crate::ui::RowHit::Background(42, None)))
        .cloned()
        .expect("the command's row is a click target");

    h.app.background_tasks.lock().unwrap().clear();
    click_at(&mut h.app, row.x + 2, row.y);
    assert!(h.app.popup.is_none(), "a vanished command opens no popup");
    assert_eq!(
        h.app.toasts.last_body(),
        Some("background command #42 is gone")
    );
}

/// The published count rect must name the cells the bar actually painted — an
/// off-by-one in `draw_statusbar` would keep the click working while aiming it
/// at the separator. On a bar too narrow for the section, truncation drops it
/// and no rect is published, so a click cannot open the panel.
#[tokio::test]
async fn the_status_count_rect_names_its_cells_and_drops_on_a_narrow_bar() {
    let mut h = Harness::native().await;
    push_background_command(&mut h, 41, "shell: sleep 30", "");

    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let rect = h.app.background_button.expect("the count publishes a rect");
    let buf = term.backend().buffer();
    let text: String = (rect.x..rect.x + rect.w)
        .filter_map(|x| {
            buf.cell(Position::new(x, rect.y))
                .map(|cell| cell.symbol().to_string())
        })
        .collect();
    assert_eq!(
        text, " bg 1 ",
        "the rect covers exactly the count's own cells"
    );

    // The command is still running, but this bar cannot show the section:
    // truncation drops it, so there is nothing to click.
    let mut narrow = Terminal::new(TestBackend::new(30, 30)).unwrap();
    narrow.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        h.app.background_button.is_none(),
        "a dropped count section publishes no rect"
    );
}

/// A section wider than the bar is re-wrapped inside the block, so the count
/// below it starts one row later than a one-row-per-section layout would place
/// it. The published rect must follow the rendered height: an under-sized
/// layout points it at the branch's overflow row instead of the count's cells.
#[tokio::test]
async fn a_wrapped_status_section_pushes_the_count_rect_to_its_real_row() {
    let mut h = Harness::native().await;
    push_background_command(&mut h, 41, "shell: sleep 30", "");
    h.app.statusbar_mode = StatusBarMode::Wrap;
    // Nerd mode gives the branch an icon and a trailing space: wider than the
    // bar's inner width, its whitespace breaks the first wrap row early, so the
    // section takes two rendered rows where a per-section count assumes one.
    h.app.icon_mode = hjkl_icons::IconMode::Nerd;
    h.app.branch = Some(format!("feature/{}", "x".repeat(48)));

    // 60 columns: the branch is wider than the bar's inner width and wraps.
    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let rect = h
        .app
        .background_button
        .expect("the count survives the wrapped branch");
    let buf = term.backend().buffer();
    let text: String = (rect.x..rect.x + rect.w)
        .filter_map(|x| {
            buf.cell(Position::new(x, rect.y))
                .map(|cell| cell.symbol().to_string())
        })
        .collect();
    assert_eq!(
        text, " bg 1 ",
        "the rect covers exactly the count's own cells"
    );

    // The branch paints across more than one row; the count cannot be on the
    // branch's first row, so the rect must sit below the row it starts on.
    let branch_row = (0..buf.area.height)
        .find(|&y| {
            (0..buf.area.width)
                .filter_map(|x| buf.cell(Position::new(x, y)))
                .map(|cell| cell.symbol())
                .collect::<String>()
                .contains("feature/")
        })
        .expect("the branch renders");
    assert!(
        rect.y > branch_row,
        "the count's rect row {} sits below the wrapped branch's first row {branch_row}",
        rect.y
    );
}

/// Past the cap the panel keeps a handful of rows and folds the rest into one
/// `… N more` row, which opens the full list — the panel never grows with the
/// registry.
#[tokio::test]
async fn the_panel_caps_its_rows_and_the_more_row_opens_the_list() {
    let mut h = Harness::new(vec![]).await;
    for id in 1..=7 {
        push_background_command(&mut h, id, &format!("shell: job {id}"), "");
    }
    let screen = h.render_h(50);
    for id in 1..=4 {
        assert!(
            screen.contains(&format!("#{id} shell: job {id}")),
            "row {id} is shown: {screen}"
        );
    }
    assert!(
        !screen.contains("#5 shell: job 5"),
        "the fifth command is folded into the more row: {screen}"
    );
    assert!(
        screen.contains("… 3 more"),
        "the folded tail is counted: {screen}"
    );

    let (row, _) = h
        .app
        .row_hits
        .iter()
        .find(|(_, hit)| matches!(hit, crate::ui::RowHit::BackgroundList))
        .cloned()
        .expect("the more row is a click target");
    click_at(&mut h.app, row.x + 2, row.y);
    let popup = h.app.popup.as_ref().expect("the full list opened");
    assert!(
        popup.text.contains("background commands (7)"),
        "the more row opens the whole list: {}",
        popup.text
    );
    assert!(
        popup.text.contains("#7 shell: job 7 — running"),
        "{}",
        popup.text
    );
}

/// A notice popup's scroll stops at the wrapped content's end: Down clamps to
/// the render pass's `max_scroll`, and PgDn/PgUp move one visible page.
#[tokio::test]
async fn notice_popup_scroll_clamps_to_the_wrapped_content() {
    let mut h = Harness::new(vec![]).await;
    // The last line is far wider than the popup, so it re-wraps into several
    // rows: the clamp has to count what the render actually wraps.
    let tail = "TAIL-MARKER";
    let log = (0..200)
        .map(|line| format!("line {line}"))
        .chain(std::iter::once(format!("{} {tail}", "wide ".repeat(120))))
        .collect::<Vec<_>>()
        .join("\n");
    push_background_command(&mut h, 9, "shell: yes", &log);
    h.submit("/background 9").await;
    h.render_h(30);
    let (max, page) = {
        let p = h.app.popup.as_ref().unwrap();
        (p.max_scroll, p.page)
    };
    assert!(max > 0, "the log is taller than the popup");
    assert!(page > 0);

    h.press(KeyCode::PageDown);
    assert_eq!(
        h.app.popup.as_ref().unwrap().scroll,
        page.min(max),
        "PgDn moves one page"
    );

    for _ in 0..(max as usize + 10) {
        h.press(KeyCode::Down);
    }
    assert_eq!(
        h.app.popup.as_ref().unwrap().scroll,
        max,
        "Down stops at the last page"
    );

    // At the clamp the last page is real content, not a blank page past the
    // end: the wrapped tail and the popup's own hint are on screen.
    let screen = h.render_h(30);
    assert!(
        screen.contains(tail),
        "the last page shows the wrapped tail: {screen}"
    );
    assert!(
        screen.contains("Esc to dismiss"),
        "the last page is not blank: {screen}"
    );

    h.press(KeyCode::PageUp);
    assert_eq!(
        h.app.popup.as_ref().unwrap().scroll,
        max.saturating_sub(page),
        "PgUp moves one page back"
    );
}

/// Opening `/background <id>` for a running command refreshes live on every
/// render as new log lines arrive and when the command finishes with a result,
/// without reopening the popup or losing scroll state.
#[tokio::test]
async fn background_detail_popup_refreshes_live_as_output_arrives_and_command_finishes() {
    let mut h = Harness::native().await;
    push_background_command(&mut h, 51, "watch: cargo test", "line 1\n");
    h.submit("/background 51").await;

    let first = h.render_h(40);
    assert!(first.contains("line 1"), "initial log renders: {first}");
    assert!(
        !first.contains("result:"),
        "running command has no result section yet: {first}"
    );
    assert!(
        h.app.spinner_live(),
        "spinner stays live while background command runs"
    );

    // Append new output while the popup stays open — re-render refreshes live.
    {
        let mut tasks = h.app.background_tasks.lock().unwrap();
        let task = tasks.iter_mut().find(|t| t.id == 51).unwrap();
        task.log.push_str("line 2 streamed live\n");
    }
    let second = h.render_h(40);
    assert!(
        second.contains("line 2 streamed live"),
        "popup updates live with newly streamed log output: {second}"
    );

    // Mark the command finished with a result — re-render shows done + result.
    {
        let mut tasks = h.app.background_tasks.lock().unwrap();
        let task = tasks.iter_mut().find(|t| t.id == 51).unwrap();
        task.done = true;
        task.result = Some("exit status: 0 (all tests passed)".to_string());
    }
    let third = h.render_h(40);
    assert!(
        third.contains("— done"),
        "popup status updates live to done: {third}"
    );
    assert!(
        third.contains("result:") && third.contains("all tests passed"),
        "popup appends result live once finished: {third}"
    );
}

/// `F3` opens the interactive `/background` list, `Down`/`Up` (and `j`/`k`)
/// move selection, `Enter` opens the selected command's live detail popup,
/// `Esc` returns to the list, and `Esc` (or `F3`) dismisses the list.
#[tokio::test]
async fn f3_opens_background_list_with_keyboard_selection_and_enter_opens_detail() {
    let mut h = Harness::native().await;

    // Empty registry: F3 shows the empty-list toast rather than an empty popup.
    h.press(KeyCode::F(3));
    assert!(h.app.popup.is_none());
    assert_eq!(h.app.toasts.last_body(), Some("no background commands"));

    push_background_command(&mut h, 61, "shell: first job", "first-output\n");
    push_background_command(&mut h, 62, "watch: second job", "second-output\n");

    // F3 opens the selectable list.
    h.press(KeyCode::F(3));
    let screen = h.render_h(40);
    assert!(
        screen.contains("#61 shell: first job — running")
            && screen.contains("#62 watch: second job — running"),
        "F3 lists all commands: {screen}"
    );

    // Down selects the second command; Enter opens its live detail popup.
    h.press(KeyCode::Down);
    h.press(KeyCode::Enter);
    let detail = h.render_h(40);
    assert!(
        detail.contains("#62 (normal)")
            && detail.contains("watch: second job")
            && detail.contains("second-output"),
        "Enter opens the selected command's detail: {detail}"
    );
    assert!(
        h.app
            .popup
            .as_ref()
            .unwrap()
            .text
            .contains("#62 (normal) — running"),
        "detail popup text names the selected running command"
    );

    // Esc from a detail opened via the list returns to the list.
    h.press(KeyCode::Esc);
    assert!(
        matches!(
            h.app.popup.as_ref().map(|p| &p.kind),
            Some(crate::app::PopupKind::BackgroundList { .. })
        ),
        "Esc returns from list-opened detail to the list"
    );

    // F3 toggles the open list closed.
    h.press(KeyCode::F(3));
    assert!(h.app.popup.is_none(), "F3 closes the open background list");
}

/// Detached commands spawned by a delegated sub-agent appear session-wide:
/// counted in the status bar, keeping `spinner_live` armed, rendered in the
/// live panel with their sub-agent owner, listed by `/background` / `F3`, and
/// openable in the live detail popup.
#[tokio::test]
async fn subagent_background_commands_appear_session_wide_in_status_panel_list_and_detail() {
    let mut h = Harness::native().await;
    let sub_bg = std::sync::Arc::new(std::sync::Mutex::new(vec![hrdr_tools::BackgroundTask {
        id: 77,
        kind: hrdr_tools::BackgroundKind::Command,
        command_type: hrdr_tools::ShellCommandType::Verify,
        label: "verify: cargo test -p hrdr-app".to_string(),
        log: "running 12 tests\n".to_string(),
        ..Default::default()
    }]));
    let sub_key = h.app.registry.next_id();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: sub_key,
        bg_id: Some(3),
        tool_id: None,
        label: "reviewer".to_string(),
        model: "m".to_string(),
        provider: None,
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::Read,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: std::sync::Arc::clone(&sub_bg),
        usage: hrdr_agent::AgentUsage::default(),
        events: hrdr_agent::event_log(),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: None,
        mailbox: hrdr_agent::Mailbox::new(),
        running: false,
        compacting: false,
        done: true,
        delivered: true,
        pinned: true,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
    });

    assert_eq!(
        h.app.running_background_commands(),
        1,
        "status-bar count includes sub-agent running commands"
    );
    assert!(
        h.app.spinner_live(),
        "spinner stays live for a running sub-agent command"
    );

    let screen = h.render_h(50);
    assert!(
        screen.contains(" bg 1 "),
        "status bar renders sub-agent running count: {screen}"
    );
    assert!(
        screen.contains("#77 [task#3 (reviewer)] verify: cargo test -p hrdr-app"),
        "live panel shows sub-agent command with owner: {screen}"
    );

    // F3 lists the sub-agent command and Enter opens its live detail popup.
    h.press(KeyCode::F(3));
    let list_screen = h.render_h(50);
    assert!(
        list_screen.contains("#77 [task#3 (reviewer)] verify: cargo test -p hrdr-app — running"),
        "background list shows sub-agent owner: {list_screen}"
    );
    h.press(KeyCode::Enter);
    let detail_screen = h.render_h(50);
    assert!(
        detail_screen.contains("#77 (verify) [task#3 (reviewer)] — running")
            && detail_screen.contains("running 12 tests"),
        "detail popup shows sub-agent owner and log: {detail_screen}"
    );

    // Live refresh works for sub-agent commands too.
    sub_bg.lock().unwrap()[0]
        .log
        .push_str("test result: ok. 12 passed\n");
    let refreshed = h.render_h(50);
    assert!(
        refreshed.contains("test result: ok. 12 passed"),
        "sub-agent command detail refreshes live: {refreshed}"
    );
}

/// The notice popup is a full page over the transcript, not a floating box: it
/// covers every row the conversation was drawn in, leaves the input and status
/// rows below it alone, and carries a `[X]` at the right end of its title row.
#[tokio::test]
async fn notice_popup_is_a_full_page_over_the_transcript() {
    let mut h = Harness::new(vec![MockReply::Text("TRANSCRIPT-MARKER".to_string())]).await;
    h.submit("say the marker").await;
    let before = h.render();
    assert!(
        before.contains("TRANSCRIPT-MARKER"),
        "the reply is in the transcript:\n{before}"
    );
    let page_height = h.app.transcript_height as usize;

    h.type_str("/cost");
    h.press(KeyCode::Enter);
    // Toasts paint over everything, including the page's top-right corner; clear
    // the turn's so the frame under test is the page itself.
    h.app.toasts = hjkl_holler::HollerBus::new();
    let screen = h.render();
    let rows: Vec<&str> = screen.lines().collect();

    assert!(
        screen.contains("tokens: ↑"),
        "the popup body renders:\n{screen}"
    );
    assert!(
        !screen.contains("TRANSCRIPT-MARKER"),
        "the page covers the transcript under it:\n{screen}"
    );
    // The page owns every row of the transcript area: its ┃ edge runs through
    // the area's last row, and the next row down (the separator above the
    // input) is outside it.
    assert!(
        rows[page_height - 1].starts_with(crate::ui::BORDER_BAR),
        "the page reaches the bottom of the transcript area: {:?}",
        rows[page_height - 1]
    );
    assert!(
        !rows[page_height].starts_with(crate::ui::BORDER_BAR),
        "the page stops above the input: {:?}",
        rows[page_height]
    );
    // Title row: the heading on the left, `[X]` at the far right.
    let title_row = rows[1].trim_end();
    assert!(
        title_row.ends_with("[X]"),
        "the close button is at the title row's right end: {title_row:?}"
    );
    assert!(
        title_row.starts_with("┃ Usage"),
        "the /cost alias opens the unified Usage page: {title_row:?}"
    );
}

/// Clicking the page's `[X]` closes it, and clicking anywhere else in the page
/// dismisses nothing: the overlay owns the transcript, so a click cannot reach a
/// block it is covering.
#[tokio::test]
async fn notice_popup_closes_on_the_close_button_and_ignores_page_clicks() {
    let mut h = Harness::new(vec![MockReply::Text("reply".to_string())]).await;
    h.submit("hello").await;
    h.type_str("/cost");
    h.press(KeyCode::Enter);
    h.render();
    let close = h.app.modal_close.expect("the page publishes its [X]");
    click_at(&mut h.app, close.x + 1, close.y);
    assert!(h.app.popup.is_none(), "clicking [X] closes the page");

    // Reopen it and click in the body instead: the page stays up.
    h.type_str("/cost");
    h.press(KeyCode::Enter);
    h.render();
    let middle = h.app.transcript_height / 2;
    click_at(&mut h.app, 10, middle);
    assert!(
        h.app.popup.is_some(),
        "a click in the page dismisses nothing"
    );
    assert!(
        h.render().contains("tokens: ↑"),
        "the page is still drawn after the click"
    );
}

/// `/errors` lists the process diagnostics ring in the same notice page:
/// entries newest last, each with its level, target and message, and Esc closes
/// the page without touching the transcript.
#[tokio::test]
async fn errors_command_lists_the_ring_newest_last() {
    let mut h = Harness::new(vec![]).await;
    let log = hrdr_app::error_log::global();
    log.push(
        hrdr_app::error_log::Level::Warn,
        "notify::inotify",
        "INOTIFY-OLD-MARKER",
    );
    log.push(
        hrdr_app::error_log::Level::Error,
        "hrdr::turn",
        "TURN-NEW-MARKER",
    );
    let turn_marker = hrdr_app::error_log::global().latest_id();

    h.submit("/errors").await;
    // A startup toast can paint over the page's title row; clear it so the frame
    // under test is the page itself.
    h.app.toasts = hjkl_holler::HollerBus::new();
    let screen = h.render();
    assert!(screen.contains("diagnostics ("), "{screen}");
    let old = screen
        .find("INOTIFY-OLD-MARKER")
        .unwrap_or_else(|| panic!("the warning is listed:\n{screen}"));
    let new = screen
        .find("TURN-NEW-MARKER")
        .unwrap_or_else(|| panic!("the error is listed:\n{screen}"));
    assert!(old < new, "newest last:\n{screen}");
    assert!(screen.contains("WARN"), "{screen}");
    assert!(screen.contains("notify::inotify"), "{screen}");
    assert!(screen.contains("hrdr::turn"), "{screen}");

    h.press(KeyCode::Esc);
    assert!(h.app.popup.is_none(), "Esc closes the page");
    assert!(
        !h.render().contains("INOTIFY-OLD-MARKER"),
        "the page is gone"
    );
    assert!(
        h.app.errors_seen >= turn_marker,
        "opening the page acknowledges the ring it listed"
    );
}

/// A captured diagnostic never reaches the terminal: the loop's poll shows one
/// hint toast per batch of unseen records, and a stream of records inside the
/// cooldown neither re-toasts nor gets acknowledged early.
#[tokio::test]
async fn unseen_diagnostics_raise_one_hint_per_batch() {
    let mut h = Harness::new(vec![]).await;
    let log = hrdr_app::error_log::ErrorLog::new(8);
    h.app.errors_seen = 0;
    log.push(
        hrdr_app::error_log::Level::Warn,
        "notify::inotify",
        "HINT-ONE",
    );
    log.push(hrdr_app::error_log::Level::Error, "hrdr::turn", "HINT-TWO");

    h.app.poll_error_log_from(&log);
    assert_eq!(
        h.app.toasts.last_body(),
        Some("2 new diagnostics — /errors to view")
    );
    assert_eq!(h.app.errors_seen, 2, "the batch is acknowledged");

    h.app.toasts = hjkl_holler::HollerBus::new();
    h.app.poll_error_log_from(&log);
    assert_eq!(h.app.toasts.last_body(), None, "no repeat for seen records");

    // Inside the cooldown a fresh record is neither toasted nor acknowledged, so
    // the toast that does fire counts the whole batch.
    log.push(hrdr_app::error_log::Level::Warn, "hrdr::turn", "HINT-THREE");
    h.app.poll_error_log_from(&log);
    assert_eq!(
        h.app.toasts.last_body(),
        None,
        "the cooldown suppresses a second toast"
    );
    assert_eq!(h.app.errors_seen, 2, "the cooled-down batch stays unseen");

    // Once the cooldown has passed, the accumulated records raise one toast.
    h.app.errors_toast_at = Some(
        std::time::Instant::now()
            .checked_sub(crate::app::ERROR_TOAST_COOLDOWN * 2)
            .expect("the cooldown fits in an Instant"),
    );
    h.app.poll_error_log_from(&log);
    assert_eq!(
        h.app.toasts.last_body(),
        Some("1 new diagnostic — /errors to view")
    );
    assert_eq!(h.app.errors_seen, 3, "the batch is acknowledged after it");
}

/// Records captured before the app existed — the temp-dir fallback, a log file
/// that could not be opened — are the ones that explain a broken log directory,
/// so they must still toast: the cursor starts at zero and the first poll raises
/// the batch instead of pre-acknowledging it.
#[tokio::test]
async fn startup_records_are_unseen_until_the_first_poll() {
    let pushed = hrdr_app::error_log::global().push(
        hrdr_app::error_log::Level::Error,
        "hrdr::logging",
        "STARTUP-LOG-MARKER",
    );

    let mut h = Harness::new(vec![]).await;
    assert_eq!(
        h.app.errors_seen, 0,
        "a fresh app starts with nothing acknowledged"
    );

    h.app.poll_error_log();
    assert!(
        h.app.toasts.last_body().is_some(),
        "the startup record raises a hint on the first poll"
    );
    assert!(
        h.app.errors_seen >= pushed,
        "the poll acknowledged the batch ({} < {pushed})",
        h.app.errors_seen
    );
}

/// The loop's poll reads the process-wide ring; nothing passes it a local one.
#[tokio::test]
async fn the_unseen_hint_reads_the_global_ring() {
    let mut h = Harness::new(vec![]).await;
    let pushed = hrdr_app::error_log::global().push(
        hrdr_app::error_log::Level::Warn,
        "hrdr::test",
        "GLOBAL-RING-MARKER",
    );

    h.app.poll_error_log();

    assert!(
        h.app.toasts.last_body().is_some(),
        "the global ring's record raises a hint"
    );
    assert!(
        h.app.errors_seen >= pushed,
        "the poll acknowledged the global ring ({} < {pushed})",
        h.app.errors_seen
    );
}

/// The page's own `[X]` closes `/errors` too, through the shared modal frame —
/// and its alias `/log` opens the same page.
#[tokio::test]
async fn errors_popup_closes_on_its_close_button() {
    let mut h = Harness::new(vec![]).await;
    hrdr_app::error_log::global().push(
        hrdr_app::error_log::Level::Warn,
        "hrdr::logging",
        "CLOSE-BUTTON-MARKER",
    );
    h.submit("/log").await;
    h.render();
    assert!(
        h.app.popup.is_some(),
        "the alias opens the diagnostics page"
    );
    let close = h.app.modal_close.expect("the page publishes its [X]");
    click_at(&mut h.app, close.x + 1, close.y);
    assert!(h.app.popup.is_none(), "clicking [X] closes the page");
}

/// `/model` renders as the same full page and its `[X]` closes the picker — the
/// shared modal frame's click path, not a second one of its own.
#[tokio::test]
async fn model_selector_is_a_full_page_closed_by_its_close_button() {
    let mut h = Harness::new(vec![]).await;
    h.app.model_selector = Some(crate::app::model_selector(vec![hrdr_agent::ModelChoice {
        provider: "zen".into(),
        model: "claude-fable-5".into(),
        provider_label: "OpenCode Zen".into(),
        model_label: "Claude Fable 5.0".into(),
        context_window: None,
    }]));
    let screen = h.render();
    let row = screen
        .lines()
        .nth(1)
        .expect("the page's title row")
        .trim_end();
    assert!(row.ends_with("[X]"), "the close button is drawn: {row:?}");
    assert!(row.starts_with("┃ models"), "the page heading: {row:?}");

    let close = h.app.modal_close.expect("the page publishes its [X]");
    click_at(&mut h.app, close.x + 1, close.y);
    assert!(
        h.app.model_selector.is_none(),
        "clicking [X] closes the picker"
    );
    assert!(!h.render().contains("Search"), "the page is gone");
}

// ---------------------------------------------------------------------------
// ASCII mode and colour depth
// ---------------------------------------------------------------------------

/// Seed a transcript that carries the runes a tool's own text writes into it
/// (`↳`), the notice prose app.rs writes, and a wide rune. `/verbose` makes the
/// tool result visible; a collapsed group would only draw its summary.
fn seed_glyph_inventory(h: &mut Harness) {
    h.app.verbose = true;
    h.app.transcript_mut().push(Entry::now(EntryKind::User(
        "plain user text: /tmp/notes.txt".into(),
    )));
    h.app.transcript_mut().push(Entry::now(EntryKind::System(
        "⚠ warning — check this · now".into(),
    )));
    h.app.transcript_mut().push(Entry::now(EntryKind::Tool {
        id: "call-1".into(),
        name: "agent".into(),
        args: "{}".into(),
        result: "↳ delegated to sub #1\n    ↳ cargo test: 155 passed\n⏸ paused\n≥ $1.24\n−1 slack\n🔑 wide rune".into(),
        ok: true,
        done: true,
    }));
}

/// An ASCII frame carries no rune from the pass's inventory — the tool-written
/// `↳` included — while ASCII user text is untouched and the geometry is the
/// Unicode frame's.
#[tokio::test]
async fn ascii_mode_removes_every_inventory_rune_and_keeps_the_geometry() {
    let mut unicode = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |_| {},
    )
    .await;
    seed_glyph_inventory(&mut unicode);
    let unicode_frame = unicode.frame();
    let unicode_text = buffer_to_string(&unicode_frame);
    assert!(
        unicode_text.contains('↳'),
        "the Unicode frame draws the tool's rune: {unicode_text:?}"
    );
    assert!(
        unicode_text.contains('🔑'),
        "the Unicode frame draws the wide rune: {unicode_text:?}"
    );
    assert!(
        unicode_text.contains('⚠'),
        "the Unicode frame draws the notice prose: {unicode_text:?}"
    );
    let mut unchanged = unicode_frame.clone();
    crate::glyphs::sanitize(
        &mut unchanged,
        hrdr_app::Glyphs::Unicode,
        hrdr_app::ColorDepth::TrueColor,
    );
    assert_eq!(
        unchanged, unicode_frame,
        "Unicode and truecolour are a no-op on a real frame"
    );

    let mut ascii = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| ui.glyph_mode = Some("ascii".to_string()),
    )
    .await;
    seed_glyph_inventory(&mut ascii);
    let ascii_frame = ascii.frame();
    let ascii_text = buffer_to_string(&ascii_frame);

    for rune in crate::glyphs::inventory() {
        assert!(
            !ascii_text.contains(rune),
            "{rune:?} survived the ASCII pass: {ascii_text:?}"
        );
    }
    assert!(
        ascii_text.contains("plain user text: /tmp/notes.txt"),
        "user-supplied ASCII text is unchanged: {ascii_text:?}"
    );
    assert!(
        ascii_text.contains("> delegated to sub #1"),
        "the tool's ↳ became >: {ascii_text:?}"
    );
    assert!(
        ascii_text.contains("> cargo test: 155 passed"),
        "the todo evidence echo's ↳ became >: {ascii_text:?}"
    );
    assert!(
        ascii_text.contains("| paused"),
        "the goal list's ⏸ became |: {ascii_text:?}"
    );
    assert!(
        ascii_text.contains("> $1.24"),
        "the cost floor's ≥ became >: {ascii_text:?}"
    );
    assert!(
        ascii_text.contains("-1 slack"),
        "a config warning's − became -: {ascii_text:?}"
    );
    assert!(
        ascii_text.contains("*  wide rune"),
        "the wide rune's first cell became *: {ascii_text:?}"
    );
    assert!(
        ascii_text.contains("! warning - check this | now"),
        "the notice prose's ⚠, em dash and · are mapped: {ascii_text:?}"
    );
    assert!(
        !private_use_glyph(&ascii_text),
        "no private-use glyph survives, hudr's own bar included: {ascii_text:?}"
    );
    // hudr's own bar: the Unicode frame draws its Nerd-Font private-use icons
    // there, and an ASCII frame must get the bar's own ASCII icons rather than
    // the `?` the glyph fallback leaves for a rune it does not know.
    let bar = |text: &str| -> String {
        text.lines()
            .find(|line| line.contains("local://test-model"))
            .expect("the hudr bar carries the model")
            .to_string()
    };
    let unicode_bar = bar(&unicode_text);
    let ascii_bar = bar(&ascii_text);
    assert!(
        private_use_glyph(&unicode_bar),
        "the Unicode bar draws hudr's Nerd icons: {unicode_bar:?}"
    );
    assert!(
        !ascii_bar.contains('?'),
        "the ASCII bar draws hudr's own ASCII icons, not the ? fallback: {ascii_bar:?}"
    );

    // Geometry: the pass substitutes a cell's symbol, never a column. Compare
    // the mapped frame with the frame it was mapped from, so the pass is the
    // only difference between them; the ASCII harness's own rows are not
    // comparable column-for-column, because its tempdir and session name differ.
    let mut mapped = unicode_frame.clone();
    crate::glyphs::sanitize(
        &mut mapped,
        hrdr_app::Glyphs::Ascii,
        hrdr_app::ColorDepth::TrueColor,
    );
    assert_geometry_holds(&unicode_frame, &mapped);
}

/// Whether `text` holds a private-use glyph — the range the Nerd Font icon set
/// lives in, and the one hudr's default bar draws.
fn private_use_glyph(text: &str) -> bool {
    text.chars().any(|c| matches!(c, '\u{e000}'..='\u{f8ff}'))
}

/// One row of a frame as its cells' symbols, in column order.
fn row_cells(buf: &Buffer) -> Vec<Vec<&str>> {
    (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| {
                    buf.cell(Position::new(x, y))
                        .expect("every cell of the area")
                        .symbol()
                })
                .collect()
        })
        .collect()
}

/// The pass substitutes one cell's symbol for ASCII, never a column: every row
/// keeps its drawn width, a `↳` a tool wrote keeps its own cell, and a row with
/// nothing to map is untouched. The row carrying a wide rune is the one place a
/// two-column glyph becomes one column, and its continuation cell stays as the
/// renderer laid it out.
fn assert_geometry_holds(unicode: &Buffer, ascii: &Buffer) {
    let unicode_rows = row_cells(unicode);
    let ascii_rows = row_cells(ascii);
    assert_eq!(
        unicode_rows.len(),
        ascii_rows.len(),
        "a mapped frame has the rows it was mapped from"
    );

    let mut tool_runes = 0;
    let mut wide_rows = 0;
    for (y, (u, a)) in unicode_rows.iter().zip(&ascii_rows).enumerate() {
        for (x, symbol) in u.iter().enumerate() {
            if *symbol == "↳" {
                tool_runes += 1;
                assert_eq!(
                    a[x], ">",
                    "row {y} column {x}: the tool's ↳ stays in its own cell"
                );
            }
        }
        let unicode_text = u.concat();
        let ascii_text = a.concat();
        if unicode_text.is_ascii() {
            assert_eq!(
                ascii_text, unicode_text,
                "row {y} has no rune to map, so it is untouched"
            );
            continue;
        }
        // A cell whose symbol draws two columns (a wide rune) is the only cell
        // whose replacement can change its row's drawn width.
        let wide: Vec<usize> = (0..u.len())
            .filter(|&x| unicode_width::UnicodeWidthStr::width(u[x]) == 2)
            .collect();
        if wide.is_empty() {
            assert_eq!(
                unicode_width::UnicodeWidthStr::width(ascii_text.trim_end()),
                unicode_width::UnicodeWidthStr::width(unicode_text.trim_end()),
                "row {y} keeps its column count: {unicode_text:?} -> {ascii_text:?}"
            );
            continue;
        }
        wide_rows += 1;
        let wide_count = wide.len();
        for x in wide {
            assert_eq!(
                unicode_width::UnicodeWidthStr::width(a[x]),
                1,
                "row {y} column {x}: the wide rune became one column"
            );
            if let Some(continuation) = u.get(x + 1) {
                assert_eq!(
                    a[x + 1],
                    *continuation,
                    "row {y} column {x}: its continuation cell is untouched"
                );
            }
        }
        // The wide rune's two columns are one glyph now; every other cell keeps
        // its own column, so the row loses exactly one column per wide rune.
        assert_eq!(
            unicode_width::UnicodeWidthStr::width(ascii_text.trim_end()) + wide_count,
            unicode_width::UnicodeWidthStr::width(unicode_text.trim_end()),
            "row {y} keeps its column count apart from the wide rune: \
             {unicode_text:?} -> {ascii_text:?}"
        );
    }
    assert!(
        tool_runes > 0,
        "the frame carries the tool-written ↳ this compares"
    );
    assert!(wide_rows > 0, "the frame carries a wide rune this compares");
}

/// No colour depth leaves every cell on the terminal's own foreground and
/// background; the default frame is proven to have colour to reset first.
#[tokio::test]
async fn color_never_resets_every_cell() {
    let mut rich = Harness::new(vec![]).await;
    let rich_frame = rich.frame();
    assert!(
        rich_frame
            .content
            .iter()
            .any(|cell| cell.fg != Color::Reset || cell.bg != Color::Reset),
        "the truecolour frame really paints colour"
    );

    let mut plain = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| ui.color = Some("never".to_string()),
    )
    .await;
    let plain_frame = plain.frame();
    assert!(
        plain_frame
            .content
            .iter()
            .all(|cell| cell.fg == Color::Reset && cell.bg == Color::Reset),
        "never leaves no cell with a colour"
    );
}

fn is_base16(color: Color) -> bool {
    !matches!(color, Color::Rgb(..) | Color::Indexed(..))
}

/// At 16 colours no RGB or 256-colour index survives — hudr's own 256-colour
/// bar included — while the theme's RGB is quantized to named base-16 colours
/// rather than reset.
#[tokio::test]
async fn color_16_maps_every_cell_to_a_base_16_colour() {
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| {
            ui.color = Some("16".to_string());
            // hudr keeps its own depth at 16; its cells are the double
            // quantization the final pass has to cover.
            ui.hudr = Some(toml::from_str("color = \"256\"").expect("a valid hudr override table"));
        },
    )
    .await;
    let frame = h.frame();

    for cell in &frame.content {
        assert!(
            is_base16(cell.fg),
            "a foreground escaped the base-16 palette: {:?}",
            cell.fg
        );
        assert!(
            is_base16(cell.bg),
            "a background escaped the base-16 palette: {:?}",
            cell.bg
        );
    }
    assert!(
        frame
            .content
            .iter()
            .any(|cell| is_base16(cell.fg) && cell.fg != Color::Reset),
        "the theme's RGB was quantized to named base-16 colours, not merely reset"
    );
}

/// An ASCII decision forces the chrome's icon set to ASCII and folds
/// `icons`/`color` into an existing `[hudr]` table.
#[tokio::test]
async fn ascii_mode_forces_ascii_icons_and_folds_the_hudr_table() {
    let h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| {
            ui.glyph_mode = Some("ascii".to_string());
            ui.color = Some("never".to_string());
            ui.icons = Some("nerd".to_string());
            ui.hudr = Some(
                toml::from_str("icons = \"nerd\"\ncolor = \"always\"")
                    .expect("a valid hudr override table"),
            );
        },
    )
    .await;

    assert_eq!(h.app.glyphs, hrdr_app::Glyphs::Ascii);
    assert_eq!(h.app.color_depth, hrdr_app::ColorDepth::None);
    assert_eq!(h.app.icon_mode, hjkl_icons::IconMode::Ascii);

    let table = h
        .app
        .hudr_overrides
        .as_ref()
        .expect("the existing table survives")
        .as_table()
        .expect("a table");
    assert_eq!(table["icons"].as_str(), Some("ascii"));
    assert_eq!(table["color"].as_str(), Some("never"));
}

/// A reload resolves the glyph set, colour depth and icon mode again, closes
/// crossterm's colour gate when the depth is `None`, and asks the driver for a
/// full repaint.
#[tokio::test]
async fn a_reload_re_resolves_glyphs_colour_and_icon_set() {
    // The gate is process-global: hold it for this test's whole window, so no
    // sibling test's reload can open it between the reload below and the
    // assertion (the lock is reentrant, so `apply_color_policy` takes it too).
    let _gate = crate::color_gate::lock();
    let mut h = Harness::new(vec![]).await;
    assert_eq!(h.app.glyphs, hrdr_app::Glyphs::Unicode);
    assert_eq!(h.app.color_depth, hrdr_app::ColorDepth::TrueColor);
    assert!(!h.app.take_repaint(), "the first frame needs no clearing");

    let ui = hrdr_app::UiConfig {
        glyph_mode: Some("ascii".to_string()),
        color: Some("never".to_string()),
        icons: Some("nerd".to_string()),
        ..Default::default()
    };
    let cfg = h.app.cfg.clone();
    // The gate is process-global: this test closes it, so it puts it back. It is
    // primed open first, because on a captured stdout crossterm memoises
    // "disabled" by itself — a gate that was never opened would satisfy the
    // assertion below whether or not the reload applies the policy.
    let was_disabled = crossterm::style::Colored::ansi_color_disabled_memoized();
    crate::apply_color_policy(hrdr_app::ColorDepth::TrueColor);
    h.app.apply_runtime_config(&cfg, &ui);

    assert_eq!(h.app.glyphs, hrdr_app::Glyphs::Ascii);
    assert_eq!(h.app.color_depth, hrdr_app::ColorDepth::None);
    assert_eq!(h.app.icon_mode, hjkl_icons::IconMode::Ascii);
    assert!(
        crossterm::style::Colored::ansi_color_disabled_memoized(),
        "the reload closed crossterm's gate, so `never` takes effect without a restart"
    );
    assert!(
        h.app.take_repaint(),
        "a changed glyph set and depth clear the screen before the next frame"
    );

    // The same decisions a second time are not a change.
    h.app.apply_runtime_config(&cfg, &ui);
    assert!(
        !h.app.take_repaint(),
        "an unchanged reload leaves the frame as it is"
    );

    let table = h
        .app
        .hudr_overrides
        .as_ref()
        .expect("a table is synthesised for the keys the frame decides")
        .as_table()
        .expect("a table");
    assert_eq!(table["icons"].as_str(), Some("ascii"));
    assert_eq!(table["color"].as_str(), Some("never"));

    // Put the process-global gate back where this test found it.
    crate::apply_color_policy(if was_disabled {
        hrdr_app::ColorDepth::None
    } else {
        hrdr_app::ColorDepth::TrueColor
    });
}

/// The repaint flag a reload raises has to reach the *terminal*, not just the
/// `App`: the frame painted before the reload is cleared before the next one, so
/// no substituted cell from it survives.
///
/// The test above proves the flag is raised; this drives the production step that
/// takes it ([`crate::tui::begin_frame`]) against a `TestBackend` that still holds
/// the old frame.
#[tokio::test]
async fn a_reload_clears_the_terminal_before_the_next_frame() {
    use ratatui::widgets::Paragraph;

    // The reload closes crossterm's process-global gate; hold it and put it back.
    let _gate = crate::color_gate::lock();
    let mut h = Harness::new(vec![]).await;
    let mut terminal = Terminal::new(TestBackend::new(20, 3)).unwrap();
    terminal
        .draw(|frame| frame.render_widget(Paragraph::new("OLD FRAME"), frame.area()))
        .unwrap();
    let painted = |terminal: &Terminal<TestBackend>| -> String {
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    };
    assert!(
        painted(&terminal).contains('O'),
        "the previous frame is on the terminal before the reload"
    );

    let was_disabled = crossterm::style::Colored::ansi_color_disabled_memoized();
    crate::apply_color_policy(hrdr_app::ColorDepth::TrueColor);
    let ui = hrdr_app::UiConfig {
        glyph_mode: Some("ascii".to_string()),
        color: Some("never".to_string()),
        ..Default::default()
    };
    let cfg = h.app.cfg.clone();
    h.app.apply_runtime_config(&cfg, &ui);
    crate::tui::begin_frame(&mut h.app, &mut terminal).expect("a test backend cannot fail");
    assert_eq!(
        painted(&terminal),
        " ".repeat(20 * 3),
        "the taken repaint flag cleared the terminal before the next frame"
    );

    // An unchanged reload takes no flag, so a frame painted after it survives.
    terminal
        .draw(|frame| frame.render_widget(Paragraph::new("NEW FRAME"), frame.area()))
        .unwrap();
    h.app.apply_runtime_config(&cfg, &ui);
    crate::tui::begin_frame(&mut h.app, &mut terminal).expect("a test backend cannot fail");
    assert!(
        painted(&terminal).contains('N'),
        "a reload that changed no decision leaves the frame as it is"
    );

    crate::apply_color_policy(if was_disabled {
        hrdr_app::ColorDepth::None
    } else {
        hrdr_app::ColorDepth::TrueColor
    });
}

/// Releasing a finished sub-agent while the user is viewing `main` closes its
/// pane and removes its `/background` row cleanly.
#[tokio::test]
async fn releasing_a_finished_subagent_while_viewing_main_closes_its_pane_and_removes_its_background_row()
 {
    let mut h = Harness::new(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let stem = "000-explore";
    let sub_key = h.app.registry.next_id();

    let mut entry = finished_subagent_entry(
        sub_key,
        hrdr_agent::Retention {
            finished_at: Some(std::time::SystemTime::now()),
            linger: Some(std::sync::Arc::new(tokio::sync::Notify::new())),
            ..Default::default()
        },
    );
    entry.bg_id = Some(7);
    entry.transcript_dir = Some(dir.path().to_path_buf());
    entry.transcript_stem = Some(stem.to_string());
    h.app.registry.register(entry);
    h.app
        .registry
        .record_subagent_run(hrdr_agent::PersistedSubagentRun {
            spawn_bg_id: 7,
            label: "explore".to_string(),
            transcript_dir: dir.path().to_path_buf(),
            transcript_stem: stem.to_string(),
            snapshot: Some(dir.path().join(format!("{stem}.json"))),
            model: hrdr_agent::ModelRef::new(hrdr_agent::ProviderName::new("local"), "haiku")
                .unwrap(),
            base_url: String::new(),
            cwd: h.app.current_cwd().into(),
            read_only: true,
            allowed_tools: None,
            sandbox: hrdr_tools::SandboxMode::None,
            unix_style_paths: false,
            finished_at: Some(std::time::SystemTime::now()),
        });
    h.app
        .background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 7,
            kind: hrdr_tools::BackgroundKind::Task,
            tool_id: Some("call-1".to_string()),
            label: "explore".to_string(),
            done: true,
            delivered: true,
            finished_at: Some(std::time::SystemTime::now()),
            result: Some("done".to_string()),
            ..Default::default()
        });
    h.app.sync_panes();

    assert_eq!(h.app.panes.active(), hrdr_app::PaneId::MAIN);
    assert!(
        h.app
            .panes
            .subs()
            .iter()
            .any(|p| p.id == hrdr_app::PaneId(sub_key)),
        "finished sub-agent pane is present before release"
    );
    assert!(
        h.app
            .background_tasks
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.id == 7),
        "background row is present before release"
    );

    assert_eq!(
        h.app.registry.release(sub_key, false),
        hrdr_agent::ReleaseOutcome::Released
    );
    h.app.background_tasks.lock().unwrap().retain(|t| t.id != 7);
    h.app.sync_panes();
    h.render_h(40);

    assert_eq!(h.app.panes.active(), hrdr_app::PaneId::MAIN);
    assert!(
        h.app.panes.subs().is_empty(),
        "released sub-agent pane closes when the user is viewing main"
    );
    assert!(
        h.app.background_tasks.lock().unwrap().is_empty(),
        "released sub-agent background row is removed"
    );
    h.submit("/background").await;
    assert!(
        h.app.popup.is_none(),
        "/background opens no popup after release"
    );
    assert_eq!(h.app.toasts.last_body(), Some("no background commands"));
}

/// Releasing a finished sub-agent while the user is viewing its pane preserves
/// its visible transcript via the view-only restored-row fallback, refuses
/// follow-up sends clearly, and lets the user switch away cleanly.
#[tokio::test]
async fn releasing_a_finished_subagent_while_viewing_its_pane_falls_back_to_view_only_transcript() {
    let mut h = Harness::new(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let stem = "001-audit";
    let finding = "audit finding: token leak in auth.rs";

    std::fs::write(
        dir.path().join(format!("{stem}.jsonl")),
        format!(
            "{}\n{}\n",
            r#"{"t":"start","model":"haiku","label":"audit","prompt":"audit auth"}"#,
            serde_json::json!({ "t": "text", "chunk": finding }),
        ),
    )
    .unwrap();
    hrdr_app::Session::new(hrdr_app::SessionState {
        name: "audit".to_string(),
        ..Default::default()
    })
    .save_to_path(&dir.path().join(format!("{stem}.json")), true)
    .unwrap();

    let sub_key = h.app.registry.next_id();
    let mut entry = finished_subagent_entry(
        sub_key,
        hrdr_agent::Retention {
            finished_at: Some(std::time::SystemTime::now()),
            linger: Some(std::sync::Arc::new(tokio::sync::Notify::new())),
            ..Default::default()
        },
    );
    entry.bg_id = Some(9);
    entry.label = "audit".to_string();
    entry.transcript_dir = Some(dir.path().to_path_buf());
    entry.transcript_stem = Some(stem.to_string());
    h.app.registry.register(entry);
    h.app
        .registry
        .record(sub_key, &hrdr_agent::AgentEvent::Text(finding.to_string()));
    h.app
        .registry
        .record(sub_key, &hrdr_agent::AgentEvent::TurnDone);
    h.app
        .registry
        .record_subagent_run(hrdr_agent::PersistedSubagentRun {
            spawn_bg_id: 9,
            label: "audit".to_string(),
            transcript_dir: dir.path().to_path_buf(),
            transcript_stem: stem.to_string(),
            snapshot: Some(dir.path().join(format!("{stem}.json"))),
            model: hrdr_agent::ModelRef::new(hrdr_agent::ProviderName::new("local"), "haiku")
                .unwrap(),
            base_url: String::new(),
            cwd: h.app.current_cwd().into(),
            read_only: true,
            allowed_tools: None,
            sandbox: hrdr_tools::SandboxMode::None,
            unix_style_paths: false,
            finished_at: Some(std::time::SystemTime::now()),
        });
    h.app
        .background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 9,
            kind: hrdr_tools::BackgroundKind::Task,
            tool_id: Some("call-1".to_string()),
            label: "audit".to_string(),
            done: true,
            delivered: true,
            finished_at: Some(std::time::SystemTime::now()),
            result: Some(finding.to_string()),
            ..Default::default()
        });

    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(sub_key));
    let before = h.render_h(40);
    assert_eq!(h.app.panes.active(), hrdr_app::PaneId(sub_key));
    assert!(
        before.contains(finding),
        "live sub-agent pane shows its transcript before release:\n{before}"
    );

    assert_eq!(
        h.app.registry.release(sub_key, false),
        hrdr_agent::ReleaseOutcome::Released
    );
    h.app.background_tasks.lock().unwrap().retain(|t| t.id != 9);
    h.app.sync_panes();
    let after = h.render_h(40);

    let fallback_id = h.app.panes.active();
    assert_ne!(
        fallback_id,
        hrdr_app::PaneId::MAIN,
        "releasing a viewed sub-agent must not drop the user back to main"
    );
    assert!(
        h.app.registry.restored(fallback_id.key()),
        "viewed released pane falls back to a view-only restored row"
    );
    assert!(
        after.contains(finding),
        "view-only fallback pane preserves the visible transcript:\n{after}"
    );

    // Steering the view-only fallback pane is refused cleanly and restores the draft.
    h.type_str("follow-up question");
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.toasts.last_body(),
        Some(hrdr_app::VIEW_ONLY_PANE_MSG),
        "sending into the released view-only pane reports that it is view-only"
    );
    assert_eq!(
        h.app.editor.content(),
        "follow-up question",
        "refused draft is restored to the composer"
    );
    assert!(
        h.app.registry.take_pending(hrdr_agent::MAIN_KEY).is_none(),
        "refused send never leaks to the main agent"
    );

    // Switching away to main works cleanly.
    h.app.focus_pane(hrdr_app::PaneId::MAIN);
    assert_eq!(h.app.panes.active(), hrdr_app::PaneId::MAIN);
    let _ = h.render_h(40);
}

fn mouse_move(column: u16, row: u16) -> crossterm::event::MouseEvent {
    crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Moved,
        column,
        row,
        modifiers: crossterm::event::KeyModifiers::NONE,
    }
}

/// Moving the pointer over a clickable row or status-bar segment paints
/// `Modifier::UNDERLINED` across its cells; with no pointer input or when the
/// pointer moves elsewhere, the cells stay un-underlined.
#[tokio::test]
async fn hovering_a_clickable_row_or_segment_underlines_its_cells_and_clears_elsewhere() {
    use ratatui::style::Modifier;

    let mut h = Harness::native().await;
    push_background_command(&mut h, 41, "shell: sleep 30", "");

    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let bg_btn = h
        .app
        .background_button
        .expect("running command publishes the bg count segment");
    let bg_row = h
        .app
        .row_hits
        .iter()
        .find_map(|(r, hit)| matches!(hit, ui::RowHit::Background(41, None)).then_some(*r))
        .expect("running command publishes a clickable panel row");

    let rect_all_underlined = |term: &Terminal<TestBackend>, rect: crate::app::HitRect| -> bool {
        let buf = term.backend().buffer();
        (rect.y..rect.y + rect.h).all(|y| {
            (rect.x..rect.x + rect.w).all(|x| {
                buf.cell(Position::new(x, y))
                    .is_some_and(|c| c.modifier.contains(Modifier::UNDERLINED))
            })
        })
    };
    let rect_any_underlined = |term: &Terminal<TestBackend>, rect: crate::app::HitRect| -> bool {
        let buf = term.backend().buffer();
        (rect.y..rect.y + rect.h).any(|y| {
            (rect.x..rect.x + rect.w).any(|x| {
                buf.cell(Position::new(x, y))
                    .is_some_and(|c| c.modifier.contains(Modifier::UNDERLINED))
            })
        })
    };

    assert!(
        !rect_any_underlined(&term, bg_row) && !rect_any_underlined(&term, bg_btn),
        "no hover modifier is painted before the terminal reports pointer motion"
    );

    assert!(h.app.on_mouse(mouse_move(bg_row.x + 1, bg_row.y)));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        rect_all_underlined(&term, bg_row),
        "hovering a clickable row underlines every cell in its hit rect"
    );
    assert!(
        !rect_any_underlined(&term, bg_btn),
        "other clickable rects stay un-underlined"
    );

    assert!(h.app.on_mouse(mouse_move(bg_btn.x + 1, bg_btn.y)));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        rect_all_underlined(&term, bg_btn),
        "hovering the status bar's bg count segment underlines its cells"
    );
    assert!(
        !rect_any_underlined(&term, bg_row),
        "moving away from the row clears its hover underline"
    );

    assert!(h.app.on_mouse(mouse_move(0, 0)));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        !rect_any_underlined(&term, bg_row) && !rect_any_underlined(&term, bg_btn),
        "moving onto a non-clickable cell clears hover everywhere"
    );
}

/// Hover is a cell modifier (`UNDERLINED`), not a glyph, so it survives both
/// the ASCII glyph pass and monochrome (`ColorDepth::None`) sanitization on a
/// modal's `[X]` close button (such as the `?` / `/help` layout).
#[tokio::test]
async fn hover_modifier_survives_ascii_and_monochrome_sanitization_on_modal_close() {
    use ratatui::style::Modifier;

    let mut h = Harness::native().await;
    h.app.glyphs = hrdr_app::Glyphs::Ascii;
    h.app.color_depth = hrdr_app::ColorDepth::None;
    h.type_str("/help");
    h.press(KeyCode::Enter);

    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let close = h.app.modal_close.expect("the help modal publishes its [X]");

    assert!(h.app.on_mouse(mouse_move(close.x + 1, close.y)));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let buf = term.backend().buffer();
    let label: String = (close.x..close.x + close.w)
        .filter_map(|x| buf.cell(Position::new(x, close.y)).map(|c| c.symbol()))
        .collect();
    assert_eq!(label, "[X]", "the close rect covers the [X] button");
    for x in close.x..close.x + close.w {
        let cell = buf.cell(Position::new(x, close.y)).unwrap();
        assert!(
            cell.modifier.contains(Modifier::UNDERLINED),
            "cell at ({x}, {}) must keep UNDERLINED after ASCII/monochrome sanitize",
            close.y
        );
    }
}

/// `MouseEventKind::Moved` reports a redraw only when the hovered hit rect
/// changes (not across non-clickable cells or within the same rect); under a
/// notice popup `[X]` and `background_button` stay hoverable while underlying
/// rows do not, and under a selector only `[X]` is hoverable.
#[tokio::test]
async fn mouse_motion_redraws_only_on_hover_target_transitions_and_respects_modals() {
    let mut h = Harness::native().await;
    push_background_command(&mut h, 42, "shell: sleep 30", "");

    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let bg_btn = h
        .app
        .background_button
        .expect("running command publishes background_button");
    let bg_row = h
        .app
        .row_hits
        .iter()
        .find_map(|(r, hit)| matches!(hit, ui::RowHit::Background(42, None)).then_some(*r))
        .expect("running command publishes a clickable row");

    assert!(
        !h.app.on_mouse(mouse_move(0, 0)),
        "moving onto a non-clickable cell from None triggers no redraw"
    );
    assert!(
        !h.app.on_mouse(mouse_move(1, 0)),
        "moving between non-clickable cells triggers no redraw"
    );
    assert!(
        h.app.on_mouse(mouse_move(bg_row.x, bg_row.y)),
        "entering a clickable row triggers a redraw"
    );
    assert_eq!(h.app.hovered_rect(), Some(bg_row));
    assert!(
        !h.app.on_mouse(mouse_move(bg_row.x + 1, bg_row.y)),
        "moving within the same clickable row triggers no redraw"
    );
    assert!(
        h.app.on_mouse(mouse_move(bg_btn.x, bg_btn.y)),
        "jumping directly to another clickable rect triggers a redraw"
    );
    assert_eq!(h.app.hovered_rect(), Some(bg_btn));
    assert!(
        h.app.on_mouse(mouse_move(0, 0)),
        "leaving a clickable rect triggers a redraw"
    );
    assert_eq!(h.app.hovered_rect(), None);
    assert!(
        !h.app.on_mouse(mouse_move(2, 0)),
        "moving to another non-clickable cell triggers no redraw"
    );

    // Open a notice popup: underlying transcript rows must not hover, while the
    // status bar's background count stays live below it and `[X]` hovers.
    h.type_str("/help");
    h.press(KeyCode::Enter);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let close = h.app.modal_close.expect("the modal publishes its [X]");

    assert!(
        !h.app.on_mouse(mouse_move(bg_row.x, bg_row.y)),
        "moving over an underlying row behind a notice popup does not hover it"
    );
    assert_eq!(h.app.hovered_rect(), None);
    assert!(
        h.app.on_mouse(mouse_move(bg_btn.x, bg_btn.y)),
        "the status bar's bg count stays hoverable under a notice popup"
    );
    assert_eq!(h.app.hovered_rect(), Some(bg_btn));
    assert!(
        h.app.on_mouse(mouse_move(close.x, close.y)),
        "entering the modal's [X] triggers a redraw"
    );
    assert_eq!(h.app.hovered_rect(), Some(close));

    // Open a selector modal: selectors intercept all mouse events beyond `[X]`,
    // so neither underlying rows nor `background_button` can be hovered.
    h.press(KeyCode::Esc);
    h.type_str("/theme");
    h.press(KeyCode::Enter);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let sel_close = h
        .app
        .modal_close
        .expect("the theme selector publishes its [X]");
    let _ = h.app.on_mouse(mouse_move(0, 0));
    assert!(
        !h.app.on_mouse(mouse_move(bg_btn.x, bg_btn.y)),
        "a selector modal blocks hovering background_button"
    );
    assert_eq!(h.app.hovered_rect(), None);
    assert!(
        h.app.on_mouse(mouse_move(sel_close.x, sel_close.y)),
        "a selector modal's [X] still hovers"
    );
    assert_eq!(h.app.hovered_rect(), Some(sel_close));

    // A terminal resize smaller than the pointer cell clears `hover`.
    h.app.clear_hover_if_oob(sel_close.x, sel_close.y);
    assert_eq!(h.app.hover, None);
}

/// A restored sub-agent run whose persisted scope cannot be verified (missing
/// `cwd`, unknown tool in `allowed_tools`) fails closed to view-only and the
/// pane reports the exact reason when the user tries to steer it.
#[tokio::test]
async fn restored_subagent_with_mismatched_scope_stays_view_only_and_reports_reason() {
    let _data_home = isolated_data_home();

    let mut a = Harness::new(vec![MockReply::Text("ready".to_string())]).await;
    a.submit("hello").await;
    a.save_drain().await;
    let id = a.app.state().id.clone().expect("session saved");
    let cwd = a.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &id);
    a.app.active_lock = None;

    let mut b = Harness::new(vec![]).await;
    let b_base_url = b.app.state().base_url.clone();
    let b_model = b.app.state().model.clone();
    let b_cwd = b.app.current_cwd();

    let sub_dir = hrdr_app::child_transcript_dir(&b_cwd, &id);
    std::fs::create_dir_all(&sub_dir).unwrap();
    std::fs::write(
        sub_dir.join("000-badtool.jsonl"),
        "{\"t\":\"start\",\"model\":\"m\",\"label\":\"badtool\",\"prompt\":\"audit\"}\n\
         {\"t\":\"text\",\"chunk\":\"done\"}\n",
    )
    .unwrap();
    let snap_path = sub_dir.join("000-badtool.json");
    let snap_state = hrdr_agent::SessionState {
        name: "badtool".into(),
        read_only: true,
        model: b_model.clone(),
        base_url: b_base_url.clone(),
        cwd: b_cwd.clone(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("audit"),
            hrdr_agent::Message::assistant("done"),
        ],
        ..Default::default()
    };
    hrdr_app::Session::new(snap_state.persisted())
        .save_to_path(&snap_path, true)
        .unwrap();

    let run = hrdr_agent::PersistedSubagentRun {
        spawn_bg_id: 5,
        label: "badtool".to_string(),
        transcript_dir: sub_dir,
        transcript_stem: "000-badtool".to_string(),
        snapshot: Some(snap_path),
        model: b_model,
        base_url: b_base_url,
        cwd: std::path::PathBuf::from(&b_cwd),
        read_only: true,
        allowed_tools: Some(vec!["read".to_string(), "ghost_tool_xyz".to_string()]),
        sandbox: hrdr_tools::SandboxMode::Read,
        unix_style_paths: true,
        finished_at: Some(std::time::SystemTime::now()),
    };
    let mut session = hrdr_app::Session::load_path(&path, true).unwrap();
    session.state.subagent_runs = vec![run];
    session.save_to_path(&path, true).unwrap();

    b.app.resume_locked_path(id, &path);
    b.app.sync_panes();

    let sub_pane = b
        .app
        .panes
        .subs()
        .first()
        .expect("view-only restored pane should exist");
    let key = sub_pane.id.key();
    assert!(
        b.app.registry.restored(key),
        "mismatched scope must fail closed to view-only"
    );
    b.app.focus_pane(hrdr_app::PaneId(key));
    b.type_str("follow up");
    b.press(KeyCode::Enter);
    assert_eq!(b.app.editor.content(), "follow up");
    let toast = b.app.toasts.last_body().expect("view-only toast shown");
    assert!(
        toast.contains("view-only:") && toast.contains("ghost_tool_xyz"),
        "pane steer toast should explain why the run is view-only: {toast}"
    );
}

/// A restored sub-agent run whose persisted scope matches cleanly is rebuilt
/// into a live steerable agent on resume: typing into its pane sends a turn to
/// the mock server carrying the snapshot's prior messages and appends to its
/// `.jsonl` transcript on disk.
#[tokio::test]
async fn restored_subagent_with_valid_scope_is_steerable_from_its_pane_and_appends_transcript() {
    let _data_home = isolated_data_home();

    let mut a = Harness::new(vec![MockReply::Text("ready".to_string())]).await;
    a.submit("hello").await;
    a.save_drain().await;
    let id = a.app.state().id.clone().expect("session saved");
    let cwd = a.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &id);
    a.app.active_lock = None;

    let mut b = Harness::new(vec![MockReply::Text(
        "pane steer reply after restart".to_string(),
    )])
    .await;
    let base_url = b.app.state().base_url.clone();
    let model = b.app.state().model.clone();
    let b_cwd = b.app.current_cwd();

    let sub_dir = hrdr_app::child_transcript_dir(&b_cwd, &id);
    std::fs::create_dir_all(&sub_dir).unwrap();
    let jsonl_path = sub_dir.join("000-explore.jsonl");
    std::fs::write(
        &jsonl_path,
        "{\"t\":\"start\",\"model\":\"m\",\"label\":\"explore\",\"prompt\":\"PRIOR_PANE_PROMPT\"}\n\
         {\"t\":\"text\",\"chunk\":\"PRIOR_PANE_ANSWER\"}\n\
         {\"t\":\"end\",\"status\":\"ok\",\"bytes\":17}\n",
    )
    .unwrap();
    let snap_path = sub_dir.join("000-explore.json");
    let snap_state = hrdr_agent::SessionState {
        name: "explore".into(),
        read_only: true,
        model: model.clone(),
        base_url: base_url.clone(),
        cwd: b_cwd.clone(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("PRIOR_PANE_PROMPT"),
            hrdr_agent::Message::assistant("PRIOR_PANE_ANSWER"),
        ],
        ..Default::default()
    };
    hrdr_app::Session::new(snap_state.persisted())
        .save_to_path(&snap_path, true)
        .unwrap();

    let run = hrdr_agent::PersistedSubagentRun {
        spawn_bg_id: 42,
        label: "explore".to_string(),
        transcript_dir: sub_dir,
        transcript_stem: "000-explore".to_string(),
        snapshot: Some(snap_path),
        model,
        base_url,
        cwd: std::path::PathBuf::from(&b_cwd),
        read_only: true,
        allowed_tools: Some(vec!["read".to_string()]),
        sandbox: hrdr_tools::SandboxMode::Read,
        unix_style_paths: true,
        finished_at: Some(std::time::SystemTime::now()),
    };
    let mut session = hrdr_app::Session::load_path(&path, true).unwrap();
    session.state.subagent_runs = vec![run];
    session.save_to_path(&path, true).unwrap();

    b.app.resume_locked_path(id, &path);
    b.app.sync_panes();

    let sub_pane = b
        .app
        .panes
        .subs()
        .first()
        .expect("rebuilt restored pane should exist");
    let key = sub_pane.id.key();
    assert!(
        !b.app.registry.restored(key),
        "valid restored run must be live, not view-only"
    );
    b.app.focus_pane(hrdr_app::PaneId(key));
    b.type_str("PANE_FOLLOWUP_PROMPT");
    b.press(KeyCode::Enter);
    assert!(
        b.app.editor.content().is_empty(),
        "steered message should be accepted from the composer"
    );

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            b.app.sync_panes();
            let text = std::fs::read_to_string(&jsonl_path).unwrap_or_default();
            if text.contains("pane steer reply after restart") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("steered restored sub-agent should append its reply to .jsonl");

    let jsonl = std::fs::read_to_string(&jsonl_path).unwrap();
    assert!(
        jsonl.contains("PRIOR_PANE_ANSWER")
            && jsonl.contains("PANE_FOLLOWUP_PROMPT")
            && jsonl.contains("pane steer reply after restart"),
        "transcript must preserve prior entries and append the steered turn: {jsonl}"
    );
}

/// Switching away from a session that has a live rebuilt restored sub-agent
/// drops its registry entry, `BackgroundTask` row, and lingering worker handle
/// cleanly, while adopting the same session again keeps it intact.
#[tokio::test]
async fn switching_sessions_drops_live_rebuilt_restored_subagents() {
    let _data_home = isolated_data_home();

    let mut a = Harness::new(vec![MockReply::Text("ready a".to_string())]).await;
    a.submit("hello a").await;
    a.save_drain().await;
    let id_a = a.app.state().id.clone().expect("session A saved");
    let cwd_a = a.app.current_cwd();
    let path_a = hrdr_app::session_file_path(&cwd_a, &id_a);
    a.app.active_lock = None;

    let mut c = Harness::new(vec![MockReply::Text("ready c".to_string())]).await;
    c.submit("hello c").await;
    c.save_drain().await;
    let id_c = c.app.state().id.clone().expect("session C saved");
    let cwd_c = c.app.current_cwd();
    let path_c = hrdr_app::session_file_path(&cwd_c, &id_c);
    c.app.active_lock = None;

    let mut b = Harness::new(vec![]).await;
    let base_url = b.app.state().base_url.clone();
    let model = b.app.state().model.clone();
    let b_cwd = b.app.current_cwd();

    let sub_dir = hrdr_app::child_transcript_dir(&b_cwd, &id_a);
    std::fs::create_dir_all(&sub_dir).unwrap();
    std::fs::write(
        sub_dir.join("000-explore.jsonl"),
        "{\"t\":\"start\",\"model\":\"m\",\"label\":\"explore\",\"prompt\":\"audit\"}\n\
         {\"t\":\"text\",\"chunk\":\"done\"}\n\
         {\"t\":\"end\",\"status\":\"ok\",\"bytes\":4}\n",
    )
    .unwrap();
    let snap_path = sub_dir.join("000-explore.json");
    let snap_state = hrdr_agent::SessionState {
        name: "explore".into(),
        read_only: true,
        model: model.clone(),
        base_url: base_url.clone(),
        cwd: b_cwd.clone(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("audit"),
            hrdr_agent::Message::assistant("done"),
        ],
        ..Default::default()
    };
    hrdr_app::Session::new(snap_state.persisted())
        .save_to_path(&snap_path, true)
        .unwrap();

    let run = hrdr_agent::PersistedSubagentRun {
        spawn_bg_id: 11,
        label: "explore".to_string(),
        transcript_dir: sub_dir,
        transcript_stem: "000-explore".to_string(),
        snapshot: Some(snap_path),
        model,
        base_url,
        cwd: std::path::PathBuf::from(&b_cwd),
        read_only: true,
        allowed_tools: Some(vec!["read".to_string()]),
        sandbox: hrdr_tools::SandboxMode::Read,
        unix_style_paths: true,
        finished_at: Some(std::time::SystemTime::now()),
    };
    let mut session_a = hrdr_app::Session::load_path(&path_a, true).unwrap();
    session_a.state.subagent_runs = vec![run];
    session_a.save_to_path(&path_a, true).unwrap();

    // Adopt session A: restored run comes back live with a bg_id and BackgroundTask row.
    b.app.resume_locked_path(id_a.clone(), &path_a);
    b.app.sync_panes();
    let (live_key, bg_id) = b
        .app
        .registry
        .with(|entries| {
            entries
                .iter()
                .find(|e| e.restored.is_some() && e.agent.is_some())
                .and_then(|e| Some((e.key, e.bg_id?)))
        })
        .expect("session A restored run should be live");
    assert!(
        b.app
            .background_tasks
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.id == bg_id),
        "live rebuilt restored run should have a BackgroundTask row"
    );
    assert_eq!(
        b.app.agent.lock().await.bg_handle_count(),
        1,
        "live rebuilt restored run should register its worker handle"
    );

    // Re-restoring session A is idempotent: same key and bg_id, no duplicates.
    b.app.restore_subagent_rows();
    b.app.sync_panes();
    let still_same = b.app.registry.with(|entries| {
        entries
            .iter()
            .filter(|e| e.restored.is_some() && e.agent.is_some())
            .map(|e| (e.key, e.bg_id))
            .collect::<Vec<_>>()
    });
    assert_eq!(
        still_same,
        vec![(live_key, Some(bg_id))],
        "re-adopting the same session must keep the live rebuilt run without duplicating"
    );

    // Switch to session C (which does not carry session A's run):
    // entry, BackgroundTask row, pane, and worker handle must all be dropped.
    b.app.resume_locked_path(id_c, &path_c);
    b.app.sync_panes();
    assert!(
        b.app.panes.subs().is_empty(),
        "stale restored sub-agent pane must be removed after switching sessions"
    );
    assert!(
        b.app
            .registry
            .with(|entries| entries.iter().all(|e| e.key != live_key)),
        "stale live rebuilt restored entry must be removed from registry"
    );
    assert!(
        b.app
            .background_tasks
            .lock()
            .unwrap()
            .iter()
            .all(|t| t.id != bg_id),
        "stale BackgroundTask row must be removed after switching sessions"
    );
    assert_eq!(
        b.app.agent.lock().await.bg_handle_count(),
        0,
        "stale worker handle must be aborted and removed from bg_handles"
    );
}

/// A background file-watcher setup finishing for an earlier directory must be
/// discarded once `/cwd` has bumped `file_watcher_generation`, while the
/// matching generation installs the new watcher.
#[tokio::test]
async fn stale_file_watcher_ready_message_is_discarded_after_cwd_change() {
    let mut h = Harness::new(vec![]).await;
    h.app.defer_startup_io = true;
    let stale_gen = h.app.file_watcher_generation;

    let next_dir = tempfile::tempdir().unwrap();
    h.app.apply_cwd(next_dir.path().to_path_buf());
    let current_gen = h.app.file_watcher_generation;
    assert!(
        current_gen > stale_gen,
        "cwd change must advance file_watcher_generation"
    );
    assert!(
        h.app.file_watcher.is_none(),
        "cwd change drops the previous watcher while the new one arms"
    );

    let stale_watcher = notify::recommended_watcher(|_| {}).expect("construct dummy watcher");
    h.app.on_turn_msg(TurnMsg::FileWatcherReady {
        generation: stale_gen,
        watcher: Box::new(stale_watcher),
    });
    assert!(
        h.app.file_watcher.is_none(),
        "stale FileWatcherReady must be discarded"
    );

    h.wait_for("current file watcher", |m| {
        matches!(
            m,
            TurnMsg::FileWatcherReady { generation, .. } if *generation == current_gen
        )
    })
    .await;
    assert!(
        h.app.file_watcher.is_some(),
        "matching FileWatcherReady installs the new watcher"
    );
}

/// Deferred startup leaves `commands` and `skills` empty until
/// `spawn_discover_extensions` delivers `TurnMsg::ExtensionsDiscovered`,
/// invalidates the completion cache on arrival, and ignores a stale generation
/// after a newer directory change.
#[tokio::test]
async fn extensions_discovered_populates_commands_and_skills_and_discards_stale_generation() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().to_path_buf();
    std::fs::create_dir_all(cwd.join(".hrdr/commands")).unwrap();
    std::fs::write(
        cwd.join(".hrdr/commands/hello.md"),
        "---\ndescription: say hello\n---\nHello!",
    )
    .unwrap();
    let skill_dir = cwd.join(".hrdr/skills/greet");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: greet\ndescription: greet the user\n---\nGreet nicely.",
    )
    .unwrap();

    let config = AgentConfig {
        cwd,
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        ..Default::default()
    };
    let mut app = App::new_with_options(config, ui, TEST_LOGO, false, true).unwrap();
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    assert!(
        app.commands.is_empty(),
        "deferred startup must not discover commands synchronously"
    );
    assert!(
        app.skills.skills.is_empty(),
        "deferred startup must not discover skills synchronously"
    );

    app.spawn_discover_extensions();
    let first_gen = app.extensions_generation;
    let before_comp_gen = app.completion_generation;
    let (generation, commands, skills) =
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let msg = rx.recv().await.expect("turn channel closed");
                match msg {
                    TurnMsg::ExtensionsDiscovered {
                        generation,
                        commands,
                        skills,
                    } => return (generation, commands, skills),
                    other => app.on_turn_msg(other),
                }
            }
        })
        .await
        .expect("timed out waiting for ExtensionsDiscovered");
    assert_eq!(generation, first_gen);
    let stale_commands = commands.clone();
    let stale_skills = skills.clone();

    app.on_turn_msg(TurnMsg::ExtensionsDiscovered {
        generation,
        commands,
        skills,
    });
    assert!(
        app.commands.iter().any(|c| c.name == "hello"),
        "discovered project command should be populated"
    );
    assert!(
        app.skills.skills.iter().any(|s| s.name == "greet"),
        "discovered project skill should be populated"
    );
    assert!(
        app.completion_generation > before_comp_gen,
        "ExtensionsDiscovered must bump completion_generation"
    );
    assert!(
        app.completion_cache.is_none(),
        "ExtensionsDiscovered must invalidate completion_cache"
    );

    let other = tempfile::tempdir().unwrap();
    app.apply_cwd(other.path().to_path_buf());
    assert!(
        app.extensions_generation > first_gen,
        "cwd change must advance extensions_generation"
    );
    assert!(!app.commands.iter().any(|c| c.name == "hello"));
    assert!(!app.skills.skills.iter().any(|s| s.name == "greet"));

    app.on_turn_msg(TurnMsg::ExtensionsDiscovered {
        generation: first_gen,
        commands: stale_commands,
        skills: stale_skills,
    });
    assert!(
        !app.commands.iter().any(|c| c.name == "hello"),
        "stale ExtensionsDiscovered must not overwrite newer commands"
    );
    assert!(
        !app.skills.skills.iter().any(|s| s.name == "greet"),
        "stale ExtensionsDiscovered must not overwrite newer skills"
    );
}

/// `spawn_connect_mcp` runs MCP server connection on a background task and
/// delivers the resulting notices through `TurnMsg::McpConnected` without
/// blocking startup.
#[tokio::test]
async fn spawn_connect_mcp_delivers_reports_without_blocking_startup() {
    let mut h = Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, |cfg| {
        cfg.mcp.push(hrdr_agent::McpServerConfig {
            name: "stub".to_string(),
            command: None,
            args: Vec::new(),
            env: std::collections::HashMap::new(),
            url: None,
            transport: None,
            headers: std::collections::HashMap::new(),
            disabled: false,
        });
    })
    .await;

    h.app.spawn_connect_mcp();
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::System(s) if s.contains("MCP 'stub'"))),
        "spawn_connect_mcp must deliver notices asynchronously via TurnMsg"
    );

    h.wait_for("mcp connected", |m| matches!(m, TurnMsg::McpConnected(_)))
        .await;
    assert!(
        h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::System(s) if s.contains("MCP 'stub' skipped"))),
        "McpConnected notice should be surfaced in the transcript"
    );
}

/// Deferred startup leaves `auto_resume` pending until `spawn_auto_resume`
/// runs on a background blocking task, renders the `"resuming session…"`
/// indicator while in flight, adopts the latest session + open-lock on
/// arrival, and preserves an explicit CLI `--model`.
#[tokio::test]
async fn async_auto_resume_adopts_latest_session_and_preserves_explicit_model() {
    let _data_home = isolated_data_home();
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let cwd_str = cwd.display().to_string();

    let saved = hrdr_app::SessionState {
        name: "Saved Session".into(),
        cwd: cwd_str.clone(),
        model: "deepseek://deepseek-v4-flash".parse().unwrap(),
        base_url: "https://api.deepseek.com/v1".into(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("earlier question"),
            hrdr_agent::Message::assistant("earlier answer"),
        ],
        transcript: vec![Entry::user("earlier question")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(131_072),
            ..Default::default()
        },
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&saved, true).unwrap().unwrap();
    let saved_id = outcome.id.clone();
    // Release the save's open-lock so the startup auto-resume can take ownership.
    drop(outcome);

    let mut config = AgentConfig {
        cwd,
        model: "agy://gemini-4-neon-high".parse().unwrap(),
        context_window: Some(524_288),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    config.providers.insert(
        "agy".to_string(),
        hrdr_agent::ProviderConfig {
            kind: Some(hrdr_agent::ProviderProtocol::Acp),
            command: Some("nonexistent-fake-agy-binary".to_string()),
            args: vec!["acp".to_string()],
            ..Default::default()
        },
    );
    let ui = hrdr_app::UiConfig {
        auto_resume: true,
        ..Default::default()
    };
    let mut app = App::new_with_options(config, ui, TEST_LOGO, true, true).unwrap();
    let mut rx = app.rx.take().expect("fresh app has its receiver");

    assert!(
        app.pending_auto_resume,
        "deferred startup must keep auto_resume pending until spawn_auto_resume"
    );
    assert!(!app.auto_resume_in_flight);
    assert!(
        app.state().id.is_none(),
        "deferred startup must not resume synchronously during App::new_with_options"
    );
    assert!(app.state().messages.is_empty());

    app.spawn_auto_resume();
    assert!(!app.pending_auto_resume);
    assert!(app.auto_resume_in_flight);
    assert!(app.spinner_live());

    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("resuming session…") || screen.contains("resuming session~"),
        "in-flight async auto_resume should display the resuming indicator:\n{screen}"
    );

    let loaded_msg = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let msg = rx.recv().await.expect("turn channel closed");
            match msg {
                msg @ TurnMsg::AutoResumeLoaded { .. } => return msg,
                other => app.on_turn_msg(other),
            }
        }
    })
    .await
    .expect("timed out waiting for AutoResumeLoaded");

    app.on_turn_msg(loaded_msg);
    app.sync_panes();

    assert!(!app.auto_resume_in_flight);
    assert_eq!(app.state().id.as_deref(), Some(saved_id.as_str()));
    assert!(
        app.active_lock.is_some(),
        "adopted async resume must hold the session open-lock"
    );
    assert_eq!(
        app.state().model.to_string(),
        "agy://gemini-4-neon-high",
        "explicit --model must be preserved across async auto_resume"
    );
    assert_eq!(app.state().usage.context_window, Some(524_288));
    assert_eq!(app.state().messages.len(), 3);
    assert!(
        app.state()
            .messages
            .iter()
            .any(|m| m.content.as_deref() == Some("earlier question")),
        "resumed session messages should be restored"
    );
    assert!(
        app.state()
            .messages
            .iter()
            .any(|m| m.content.as_deref() == Some("earlier answer")),
        "resumed session messages should include earlier assistant reply"
    );
    let path = hrdr_app::session_file_path(&cwd_str, &saved_id);
    assert!(
        matches!(
            hrdr_app::Session::open_path(&path, true),
            Err(hrdr_app::OpenError::Busy { .. })
        ),
        "resumed session file must remain locked by the active app"
    );
}

/// If the user starts a new session (`/new` / `clear_all`) or submits a prompt
/// before `TurnMsg::AutoResumeLoaded` arrives, the late resume is discarded
/// without clobbering the new session, and its `SessionLock` is released so
/// the session file can be locked again.
#[tokio::test]
async fn async_auto_resume_is_discarded_after_new_session_or_submit() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![MockReply::Text("fresh reply".into())]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let cwd_str = cwd.display().to_string();

    let saved = hrdr_app::SessionState {
        name: "Old Session".into(),
        cwd: cwd_str.clone(),
        model: "local://test-model".parse().unwrap(),
        base_url: mock.base_url.clone(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("stale prompt"),
            hrdr_agent::Message::assistant("stale answer"),
        ],
        transcript: vec![Entry::user("stale prompt")],
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&saved, true).unwrap().unwrap();
    let saved_id = outcome.id.clone();
    drop(outcome);
    let path = hrdr_app::session_file_path(&cwd_str, &saved_id);

    let config = AgentConfig {
        base_url: mock.base_url.clone(),
        model: "local://test-model".parse().unwrap(),
        cwd,
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: true,
        ..Default::default()
    };
    let mut app = App::new_with_options(config, ui, TEST_LOGO, false, true).unwrap();
    let mut rx = app.rx.take().expect("fresh app has its receiver");

    // 1. `/new` (`clear_all`) before the in-flight resume arrives.
    app.spawn_auto_resume();
    let (generation, loaded) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let msg = rx.recv().await.expect("turn channel closed");
            match msg {
                TurnMsg::AutoResumeLoaded { generation, loaded } => return (generation, loaded),
                other => app.on_turn_msg(other),
            }
        }
    })
    .await
    .expect("timed out waiting for AutoResumeLoaded");
    assert!(
        loaded.is_some(),
        "background auto_resume should have found and locked the saved session"
    );
    assert!(
        matches!(
            hrdr_app::Session::open_path(&path, true),
            Err(hrdr_app::OpenError::Busy { .. })
        ),
        "in-flight loaded payload holds the session lock before delivery"
    );

    app.clear_all();
    assert!(!app.auto_resume_in_flight);
    app.on_turn_msg(TurnMsg::AutoResumeLoaded { generation, loaded });
    assert!(
        app.state().id.is_none(),
        "stale AutoResumeLoaded after /new must not adopt the old session"
    );
    assert!(app.state().messages.is_empty());
    assert!(app.active_lock.is_none());
    let (_, lock) = hrdr_app::Session::open_path(&path, true)
        .expect("discarding stale AutoResumeLoaded must release its SessionLock");
    drop(lock);

    // 2. Submitting a user prompt before the in-flight resume arrives.
    app.pending_auto_resume = true;
    app.spawn_auto_resume();
    let (gen2, loaded2) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let msg = rx.recv().await.expect("turn channel closed");
            match msg {
                TurnMsg::AutoResumeLoaded { generation, loaded } => return (generation, loaded),
                other => app.on_turn_msg(other),
            }
        }
    })
    .await
    .expect("timed out waiting for second AutoResumeLoaded");
    assert!(loaded2.is_some());

    app.submit_input("brand new prompt".to_string());
    assert!(!app.auto_resume_in_flight);
    app.on_turn_msg(TurnMsg::AutoResumeLoaded {
        generation: gen2,
        loaded: loaded2,
    });
    assert_ne!(
        app.state().id.as_deref(),
        Some(saved_id.as_str()),
        "stale AutoResumeLoaded after prompt submit must not overwrite the new session"
    );
    let (_, lock2) = hrdr_app::Session::open_path(&path, true)
        .expect("discarding stale AutoResumeLoaded after submit must release its SessionLock");
    drop(lock2);
    // Clean up the spawned turn before exiting the test.
    if app.running() {
        app.cancel_turn();
    }
}

/// Tail-first async `auto_resume` renders the newest turns immediately on
/// `TurnMsg::AutoResumeLoaded`, then backfills the skipped older prefix via
/// `TurnMsg::TranscriptBackfill` without shifting `scroll_offset` or jumping
/// the viewport; a stale backfill arriving after `/new` is discarded.
#[tokio::test]
async fn tail_first_async_auto_resume_renders_latest_turns_then_backfills_older_history_without_scroll_jump()
 {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let cwd_str = cwd.display().to_string();

    let total_turns = hrdr_app::DEFAULT_TAIL_RESUME_TURNS + 4;
    let mut messages = vec![hrdr_agent::Message::system("sys")];
    for turn in 0..total_turns {
        messages.push(hrdr_agent::Message::user(format!("prompt turn {turn:02}")));
        messages.push(hrdr_agent::Message::assistant(format!(
            "reply turn {turn:02}\nline two of turn {turn:02}\nline three of turn {turn:02}"
        )));
    }
    let saved = hrdr_app::SessionState {
        name: "Long History".into(),
        cwd: cwd_str.clone(),
        model: "local://test-model".parse().unwrap(),
        base_url: mock.base_url.clone(),
        messages,
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&saved, true).unwrap().unwrap();
    let saved_id = outcome.id.clone();
    drop(outcome);

    // Write the sibling `<id>.jsonl` with `total_turns` Start/Text/End turns.
    let jsonl_path = hrdr_app::session_transcript_path(&cwd_str, &saved_id);
    let mut jsonl = String::new();
    for turn in 0..total_turns {
        let start = serde_json::json!({
            "t": "start",
            "model": "local://test-model",
            "label": "main",
            "prompt": format!("prompt turn {turn:02}"),
            "ts": 1_700_000_000u64 + turn as u64,
        });
        let text = serde_json::json!({
            "t": "text",
            "chunk": format!("reply turn {turn:02}\nline two of turn {turn:02}\nline three of turn {turn:02}"),
        });
        let end = serde_json::json!({
            "t": "end",
            "status": "ok",
            "bytes": 64,
            "ts": 1_700_000_100u64 + turn as u64,
        });
        jsonl.push_str(&start.to_string());
        jsonl.push('\n');
        jsonl.push_str(&text.to_string());
        jsonl.push('\n');
        jsonl.push_str(&end.to_string());
        jsonl.push('\n');
    }
    std::fs::write(&jsonl_path, jsonl).unwrap();

    let config = AgentConfig {
        base_url: mock.base_url.clone(),
        model: "local://test-model".parse().unwrap(),
        cwd,
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: true,
        ..Default::default()
    };
    let mut app = App::new_with_options(config, ui, TEST_LOGO, false, true).unwrap();
    let mut rx = app.rx.take().expect("fresh app has its receiver");

    app.spawn_auto_resume();
    let loaded_msg = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let msg = rx.recv().await.expect("turn channel closed");
            match msg {
                msg @ TurnMsg::AutoResumeLoaded { .. } => return msg,
                other => app.on_turn_msg(other),
            }
        }
    })
    .await
    .expect("timed out waiting for AutoResumeLoaded");

    app.on_turn_msg(loaded_msg);
    app.sync_panes();

    // Tail-first phase: only the newest `DEFAULT_TAIL_RESUME_TURNS` turns are
    // present immediately (turns 4..12), while turns 0..4 have not been
    // backfilled yet.
    let initial_users: Vec<String> = app
        .transcript()
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::User(s) => Some(s.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        initial_users.len(),
        hrdr_app::DEFAULT_TAIL_RESUME_TURNS,
        "initial tail-first resume should load only the newest turns: {initial_users:?}"
    );
    assert_eq!(initial_users[0], "prompt turn 04");
    assert_eq!(
        initial_users.last().map(String::as_str),
        Some("prompt turn 11")
    );

    // Render and scroll up 4 rows from the bottom so we can verify viewport
    // preservation across the backfill.
    let mut term = Terminal::new(TestBackend::new(90, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut app)).unwrap();
    assert!(
        app.max_scroll >= 4,
        "expected scrollable tail viewport, got max_scroll={}",
        app.max_scroll
    );
    app.scroll_offset = 4;
    term.draw(|f| ui::draw(f, &mut app)).unwrap();
    let before_max_scroll = app.max_scroll;
    let before_rows: Vec<String> = {
        let buf = term.backend().buffer();
        let rect = app.transcript_rect;
        (rect.y..rect.y + rect.h)
            .map(|y| {
                (rect.x..rect.x + rect.w)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    };

    // Bumping `auto_resume_generation` after adoption (e.g. submitting a
    // follow-up prompt or running `/cwd`) must NOT drop an in-flight prefix
    // backfill for the already-adopted session.
    app.cancel_pending_auto_resume();

    // Receive and apply the background prefix backfill.
    let backfill_msg = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let msg = rx.recv().await.expect("turn channel closed");
            match msg {
                msg @ TurnMsg::TranscriptBackfill { .. } => return msg,
                other => app.on_turn_msg(other),
            }
        }
    })
    .await
    .expect("timed out waiting for TranscriptBackfill");
    let backfill_generation = match &backfill_msg {
        TurnMsg::TranscriptBackfill { generation, .. } => *generation,
        _ => unreachable!(),
    };

    let rev_before = app.transcript_view_revision;
    app.on_turn_msg(backfill_msg);
    app.sync_panes();
    assert!(
        app.transcript_view_revision > rev_before,
        "TranscriptBackfill must bump transcript_view_revision"
    );

    let all_users: Vec<String> = app
        .transcript()
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::User(s) => Some(s.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(all_users.len(), total_turns);
    assert_eq!(all_users[0], "prompt turn 00");
    assert_eq!(all_users[4], "prompt turn 04");
    assert_eq!(all_users[total_turns - 1], "prompt turn 11");

    // Re-render and verify zero viewport jump: scroll_offset stays 4,
    // max_scroll grew for the prepended history, and the visible transcript
    // rows are identical.
    term.draw(|f| ui::draw(f, &mut app)).unwrap();
    assert_eq!(
        app.scroll_offset, 4,
        "backfill must preserve scroll_offset without jumping"
    );
    assert!(
        app.max_scroll > before_max_scroll,
        "backfill must increase max_scroll (before={before_max_scroll}, after={})",
        app.max_scroll
    );
    let after_rows: Vec<String> = {
        let buf = term.backend().buffer();
        let rect = app.transcript_rect;
        (rect.y..rect.y + rect.h)
            .map(|y| {
                (rect.x..rect.x + rect.w)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    };
    assert_eq!(
        after_rows, before_rows,
        "visible transcript rows must not shift when older history is backfilled"
    );

    // Stale backfill arriving after `/new` (`clear_all`) must be discarded.
    app.clear_all();
    let fresh_len = app.transcript().len();
    app.on_turn_msg(TurnMsg::TranscriptBackfill {
        generation: backfill_generation,
        session_id: saved_id,
        older_entries: vec![Entry::user("stale older turn")],
    });
    assert_eq!(
        app.transcript().len(),
        fresh_len,
        "stale TranscriptBackfill after /new must be discarded"
    );
    assert!(
        !app.transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(s) if s == "stale older turn"))
    );
}

#[tokio::test]
async fn usage_command_and_cost_alias_open_unified_usage_page_and_refresh_providers() {
    let mut h = Harness::new(vec![]).await;

    // 1. Primary `/usage` command opens the unified page immediately with
    //    session summary and loading indicator.
    h.type_str("/usage");
    h.press(KeyCode::Enter);
    let open = h.app.popup.as_ref().expect("usage popup is open");
    assert_eq!(open.kind, crate::app::PopupKind::Usage);
    assert!(open.text.starts_with("Usage\n"), "{}", open.text);
    assert!(open.text.contains("tokens: ↑"), "{}", open.text);
    assert!(
        open.text.contains("refreshing provider usage…"),
        "{}",
        open.text
    );

    // 2. Deliver refreshed provider snapshots covering Subscription, Prepaid,
    //    Metered, ACP, and an inline fetch error.
    let future_reset = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        + 7_500;
    let snapshots = vec![
        hrdr_app::ProviderUsageSnapshot {
            provider: "chatgpt".to_string(),
            auth_kind: hrdr_app::ProviderAuthKind::OAuth,
            billing: hrdr_app::ProviderBilling::Subscription {
                tier: Some("Plus".to_string()),
                pools: vec![hrdr_app::QuotaPool {
                    id: "codex".to_string(),
                    label: None,
                    description: None,
                    url: None,
                    state: Some(hrdr_app::QuotaPoolState::Available),
                    meters: vec![hrdr_app::QuotaMeter {
                        id: "5h".to_string(),
                        used_pct: Some(40.0),
                        resets_at: Some(future_reset),
                        ..Default::default()
                    }],
                }],
            },
            weekly: hrdr_app::PeriodTotals::default(),
            monthly: hrdr_app::PeriodTotals::default(),
            source: hrdr_app::UsageSource::ResponseHeaders,
            fetched_at: Some(future_reset.saturating_sub(7_500)),
            error: None,
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        },
        hrdr_app::ProviderUsageSnapshot {
            provider: "deepseek".to_string(),
            auth_kind: hrdr_app::ProviderAuthKind::ApiKey,
            billing: hrdr_app::ProviderBilling::Prepaid {
                balances: vec![hrdr_app::PrepaidBalance {
                    currency: "USD".to_string(),
                    total: 12.34,
                    granted: Some(2.0),
                    topped_up: Some(10.34),
                    is_available: true,
                }],
            },
            weekly: hrdr_app::PeriodTotals {
                cost_usd: 1.25,
                input_tokens: 12_000,
                output_tokens: 3_000,
                requests: 4,
                ..Default::default()
            },
            monthly: hrdr_app::PeriodTotals {
                cost_usd: 4.50,
                input_tokens: 40_000,
                output_tokens: 10_000,
                requests: 12,
                ..Default::default()
            },
            source: hrdr_app::UsageSource::HttpFetch,
            fetched_at: Some(future_reset.saturating_sub(7_500)),
            error: None,
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        },
        hrdr_app::ProviderUsageSnapshot {
            provider: "openai".to_string(),
            auth_kind: hrdr_app::ProviderAuthKind::ApiKey,
            billing: hrdr_app::ProviderBilling::Metered,
            weekly: hrdr_app::PeriodTotals {
                cost_usd: 3.50,
                input_tokens: 25_000,
                output_tokens: 5_000,
                requests: 7,
                ..Default::default()
            },
            monthly: hrdr_app::PeriodTotals {
                cost_usd: 14.25,
                input_tokens: 100_000,
                output_tokens: 20_000,
                requests: 28,
                ..Default::default()
            },
            source: hrdr_app::UsageSource::None,
            fetched_at: None,
            error: None,
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        },
        hrdr_app::ProviderUsageSnapshot {
            provider: "agy".to_string(),
            auth_kind: hrdr_app::ProviderAuthKind::Acp,
            billing: hrdr_app::ProviderBilling::Acp {
                tier: Some("Ultra".to_string()),
                pools: Vec::new(),
                billing: Some(hrdr_agent::acp::AcpBilling::Subscription),
                session_cost: std::collections::BTreeMap::from([("USD".to_string(), 1.5)]),
            },
            weekly: hrdr_app::PeriodTotals {
                cost_usd: 0.0,
                input_tokens: 8_000,
                output_tokens: 2_000,
                requests: 3,
                ..Default::default()
            },
            monthly: hrdr_app::PeriodTotals {
                cost_usd: 0.0,
                input_tokens: 16_000,
                output_tokens: 4_000,
                requests: 6,
                ..Default::default()
            },
            source: hrdr_app::UsageSource::None,
            fetched_at: None,
            error: None,
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        },
        hrdr_app::ProviderUsageSnapshot {
            provider: "openrouter".to_string(),
            auth_kind: hrdr_app::ProviderAuthKind::ApiKey,
            billing: hrdr_app::ProviderBilling::Prepaid {
                balances: Vec::new(),
            },
            weekly: hrdr_app::PeriodTotals::default(),
            monthly: hrdr_app::PeriodTotals::default(),
            source: hrdr_app::UsageSource::None,
            fetched_at: None,
            error: Some("OpenRouter key request failed with HTTP 503".to_string()),
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        },
    ];
    h.app
        .on_turn_msg(TurnMsg::ProviderUsageRefreshed(snapshots.clone()));
    let popup_text = h
        .app
        .popup
        .as_ref()
        .expect("usage popup stays open")
        .text
        .clone();
    assert!(
        !popup_text.contains("refreshing provider usage…"),
        "loading indicator clears after refresh:\n{popup_text}"
    );
    assert!(
        popup_text.contains("chatgpt (oauth) · Plus"),
        "{popup_text}"
    );
    assert!(popup_text.contains("[████░░░░░░]"), "{popup_text}");
    assert!(popup_text.contains("40%"), "{popup_text}");
    assert!(popup_text.contains("resets in"), "{popup_text}");
    assert!(
        popup_text.contains("$12.34 USD (granted $2.00 · topped-up $10.34)"),
        "{popup_text}"
    );
    assert!(popup_text.contains("7d: $3.50"), "{popup_text}");
    assert!(popup_text.contains("30d: $14.25"), "{popup_text}");
    assert!(popup_text.contains("agy (acp) · Ultra"), "{popup_text}");
    // A subscription agent's reported cost is labelled, not spend.
    assert!(popup_text.contains("billing: subscription"), "{popup_text}");
    assert!(
        popup_text.contains("agent session cost: $1.50 (API-equivalent, not counted as spend)"),
        "{popup_text}"
    );
    assert!(
        popup_text.contains("error: OpenRouter key request failed with HTTP 503"),
        "{popup_text}"
    );

    let unicode_screen = h.render();
    assert!(
        unicode_screen.contains("[████░░░░░░]"),
        "unicode bar renders:\n{unicode_screen}"
    );
    // Scroll down to the popup footer and verify the manual refresh hint.
    h.press(KeyCode::PageDown);
    let scrolled_screen = h.render();
    assert!(
        scrolled_screen.contains("r to refresh"),
        "usage popup advertises manual refresh:\n{scrolled_screen}"
    );
    h.press(KeyCode::PageUp);

    // 3. Pressing `r` triggers a manual refresh and ASCII mode renders ASCII
    //    progress bar glyphs (`[####......]`).
    h.app.glyphs = hrdr_app::Glyphs::Ascii;
    h.press(KeyCode::Char('r'));
    assert!(
        h.app.provider_usage_loading,
        "pressing r starts a background refresh"
    );
    let ascii_text = h.app.popup.as_ref().unwrap().text.clone();
    assert!(
        ascii_text.contains("[####......]"),
        "ASCII mode uses ASCII bar glyphs:\n{ascii_text}"
    );
    assert!(
        !ascii_text.contains('█') && !ascii_text.contains('░'),
        "no Unicode bar blocks in ASCII mode:\n{ascii_text}"
    );
    let ascii_screen = h.render();
    assert!(
        ascii_screen.contains("[####......]"),
        "ASCII screen renders ASCII bar:\n{ascii_screen}"
    );

    // 4. Esc closes the page, and `/cost` alias opens the exact same Usage page.
    h.press(KeyCode::Esc);
    assert!(h.app.popup.is_none());

    h.type_str("/cost");
    h.press(KeyCode::Enter);
    let alias_popup = h.app.popup.as_ref().expect("/cost opens the usage popup");
    assert_eq!(alias_popup.kind, crate::app::PopupKind::Usage);
    assert!(
        alias_popup.text.starts_with("Usage\n"),
        "{}",
        alias_popup.text
    );
    assert!(
        alias_popup.text.contains("chatgpt (oauth) · Plus"),
        "{}",
        alias_popup.text
    );
}

#[tokio::test]
async fn status_bar_switches_provider_quota_when_focusing_a_subagent_on_another_provider() {
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| {
            ui.statusbar_renderer = Some("native".to_string());
        },
    )
    .await;

    // Configure main pane on `chatgpt://gpt-5` with live OAuth quota.
    h.app.registry.update(hrdr_agent::MAIN_KEY, |entry| {
        entry.provider = Some("chatgpt".to_string());
        entry.model = "gpt-5".to_string();
        entry.usage.context_window = Some(200_000);
        entry.usage.tokens_in = 1_500;
        entry.usage.tokens_out = 250;
        entry.usage.cost_usd = 0.4;
        entry.usage.rate_limits = Some(hrdr_agent::RateLimits {
            requests: Some(hrdr_agent::RateLimitBucket {
                limit: 100,
                remaining: 60,
                reset_in_seconds: Some(3600),
            }),
            ..Default::default()
        });
    });

    // Register a sub-agent running `deepseek://deepseek-chat` and one running `agy://gemini-4-neon`.
    let deepseek_key = h.app.registry.next_id();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: deepseek_key,
        bg_id: None,
        tool_id: None,
        label: "researcher".to_string(),
        model: "deepseek-chat".to_string(),
        provider: Some("deepseek".to_string()),
        base_url: "https://api.deepseek.com/v1".to_string(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: hrdr_app::SessionUsage {
            tokens_in: 4_000,
            tokens_out: 900,
            context_window: Some(64_000),
            cost_usd: 0.15,
            ..Default::default()
        },
        events: hrdr_agent::event_log(),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: None,
        mailbox: hrdr_agent::Mailbox::new(),
        running: false,
        compacting: false,
        done: false,
        delivered: false,
        pinned: true,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
    });

    let agy_key = h.app.registry.next_id();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: agy_key,
        bg_id: None,
        tool_id: None,
        label: "planner".to_string(),
        model: "gemini-4-neon".to_string(),
        provider: Some("agy".to_string()),
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: hrdr_app::SessionUsage {
            tokens_in: 2_000,
            tokens_out: 500,
            context_window: Some(512_000),
            cost_usd: 0.0,
            ..Default::default()
        },
        events: hrdr_agent::event_log(),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: None,
        mailbox: hrdr_agent::Mailbox::new(),
        running: false,
        compacting: false,
        done: false,
        delivered: false,
        pinned: true,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
    });

    // Before any `/usage` snapshot arrives, the live `rate_limits` fallback
    // badge reports used % consistently (`remaining: 60 / limit: 100` -> 40%).
    h.app.sync_panes();
    let live_fallback_screen = h.render();
    assert!(
        live_fallback_screen.contains("requests 40%"),
        "live rate_limits fallback badge must report used %:\n{live_fallback_screen}"
    );

    // Populate cached connected-provider usage snapshots for all three providers.
    h.app.on_turn_msg(TurnMsg::ProviderUsageRefreshed(vec![
        hrdr_app::ProviderUsageSnapshot {
            provider: "chatgpt".to_string(),
            auth_kind: hrdr_app::ProviderAuthKind::OAuth,
            billing: hrdr_app::ProviderBilling::Subscription {
                tier: Some("Plus".to_string()),
                pools: vec![hrdr_app::QuotaPool {
                    id: "codex".to_string(),
                    label: None,
                    description: None,
                    url: None,
                    state: Some(hrdr_app::QuotaPoolState::Available),
                    meters: vec![hrdr_app::QuotaMeter {
                        id: "5h".to_string(),
                        used_pct: Some(40.0),
                        resets_at: None,
                        ..Default::default()
                    }],
                }],
            },
            weekly: hrdr_app::PeriodTotals::default(),
            monthly: hrdr_app::PeriodTotals::default(),
            source: hrdr_app::UsageSource::None,
            fetched_at: None,
            error: None,
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        },
        hrdr_app::ProviderUsageSnapshot {
            provider: "deepseek".to_string(),
            auth_kind: hrdr_app::ProviderAuthKind::ApiKey,
            billing: hrdr_app::ProviderBilling::Prepaid {
                balances: vec![hrdr_app::PrepaidBalance {
                    currency: "USD".to_string(),
                    total: 12.34,
                    granted: None,
                    topped_up: None,
                    is_available: true,
                }],
            },
            weekly: hrdr_app::PeriodTotals::default(),
            monthly: hrdr_app::PeriodTotals::default(),
            source: hrdr_app::UsageSource::None,
            fetched_at: None,
            error: None,
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        },
        hrdr_app::ProviderUsageSnapshot {
            provider: "agy".to_string(),
            auth_kind: hrdr_app::ProviderAuthKind::Acp,
            billing: hrdr_app::ProviderBilling::Acp {
                tier: Some("Ultra".to_string()),
                pools: Vec::new(),
                billing: None,
                session_cost: std::collections::BTreeMap::new(),
            },
            weekly: hrdr_app::PeriodTotals::default(),
            monthly: hrdr_app::PeriodTotals::default(),
            source: hrdr_app::UsageSource::None,
            fetched_at: None,
            error: None,
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        },
    ]));
    h.app.sync_panes();

    // 1. Main pane focused: statusline payload carries openai/chatgpt's quota, and
    //    native bar displays openai://gpt-5 + chatgpt's subscription badge.
    let main_payload: serde_json::Value =
        serde_json::from_str(&super::statusline::payload_for(&h.app)).expect("valid JSON");
    assert_eq!(main_payload["provider"], "openai");
    assert_eq!(main_payload["model"], "gpt-5");
    assert_eq!(main_payload["context_window"], 200_000);
    assert!(
        main_payload.get("quota").is_some(),
        "main chatgpt/openai pane carries its quota: {main_payload}"
    );
    let main_screen = h.render();
    assert!(main_screen.contains("openai://gpt-5"), "{main_screen}");
    assert!(main_screen.contains("Plus · 5h 40%"), "{main_screen}");

    // 2. Focus deepseek sub-agent: statusline payload switches to deepseek and
    //    its own context window, keeps the session's cost, and OMITS chatgpt's
    //    OAuth quota; native bar shows deepseek's prepaid balance instead of
    //    chatgpt's quota.
    h.app.panes.focus(hrdr_app::PaneId(deepseek_key));
    let ds_payload: serde_json::Value =
        serde_json::from_str(&super::statusline::payload_for(&h.app)).expect("valid JSON");
    assert_eq!(ds_payload["provider"], "deepseek");
    assert_eq!(ds_payload["model"], "deepseek-chat");
    assert_eq!(ds_payload["context_window"], 64_000);
    assert_eq!(
        ds_payload["cost_usd"], 0.4,
        "the session's cost, not the sub-agent's"
    );
    assert!(
        ds_payload.get("quota").is_none(),
        "deepseek sub-agent must NOT leak chatgpt's OAuth quota: {ds_payload}"
    );
    let ds_screen = h.render();
    assert!(
        ds_screen.contains("deepseek://deepseek-chat"),
        "{ds_screen}"
    );
    assert!(ds_screen.contains("bal $12.34"), "{ds_screen}");
    assert!(
        !ds_screen.contains("5h 40%"),
        "chatgpt quota must not appear on deepseek sub-agent bar:\n{ds_screen}"
    );

    // 3. Focus agy ACP sub-agent: switches to agy's tier & context window,
    //    omitting both chatgpt's quota and deepseek's balance.
    h.app.panes.focus(hrdr_app::PaneId(agy_key));
    let agy_payload: serde_json::Value =
        serde_json::from_str(&super::statusline::payload_for(&h.app)).expect("valid JSON");
    assert_eq!(agy_payload["provider"], "agy");
    assert_eq!(agy_payload["model"], "gemini-4-neon");
    assert_eq!(agy_payload["context_window"], 512_000);
    assert!(
        agy_payload.get("quota").is_none(),
        "agy sub-agent must NOT leak chatgpt's OAuth quota: {agy_payload}"
    );
    let agy_screen = h.render();
    assert!(agy_screen.contains("agy://gemini-4-neon"), "{agy_screen}");
    assert!(agy_screen.contains("Ultra"), "{agy_screen}");
    assert!(
        !agy_screen.contains("5h 40%") && !agy_screen.contains("bal $12.34"),
        "unrelated provider quota/balance must not appear on agy bar:\n{agy_screen}"
    );
}

/// `/usage` lists every pool and meter a provider reports, in Unicode and ASCII
/// bars; an exhausted pool and a warning or exceeded meter are named, a status
/// this build does not know stays neutral, and the status bar shows the first
/// two meters with the worst trouble.
#[tokio::test]
async fn usage_page_and_status_bar_show_every_quota_pool_and_meter() {
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| {
            ui.statusbar_renderer = Some("native".to_string());
        },
    )
    .await;
    h.app.registry.update(hrdr_agent::MAIN_KEY, |entry| {
        entry.provider = Some("claude-acp".to_string());
        entry.model = "opus".to_string();
    });
    h.app.sync_panes();

    let future_reset = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        + 7_500;
    let unknown_status: hrdr_app::QuotaMeterStatus =
        serde_json::from_value(serde_json::json!("throttled")).expect("an unknown status decodes");
    assert_eq!(unknown_status, hrdr_app::QuotaMeterStatus::Unknown);
    let pools = vec![
        hrdr_app::QuotaPool {
            id: "beta".to_string(),
            label: None,
            description: None,
            url: None,
            state: Some(hrdr_app::QuotaPoolState::Unavailable),
            meters: vec![hrdr_app::QuotaMeter {
                id: "beta_requests".to_string(),
                used_pct: Some(10.0),
                ..Default::default()
            }],
        },
        hrdr_app::QuotaPool {
            id: "plan".to_string(),
            label: Some("Plan".to_string()),
            description: Some("Claude Max plan".to_string()),
            url: Some("https://claude.ai/settings/usage".to_string()),
            state: Some(hrdr_app::QuotaPoolState::Available),
            meters: vec![
                hrdr_app::QuotaMeter {
                    id: "five_hour".to_string(),
                    label: Some("5h".to_string()),
                    used_pct: Some(40.0),
                    window_secs: Some(18_000),
                    resets_at: Some(future_reset),
                    status: Some(hrdr_app::QuotaMeterStatus::Ok),
                    ..Default::default()
                },
                hrdr_app::QuotaMeter {
                    id: "seven_day".to_string(),
                    label: Some("7d".to_string()),
                    used_pct: Some(85.0),
                    window_secs: Some(604_800),
                    status: Some(hrdr_app::QuotaMeterStatus::Warning),
                    ..Default::default()
                },
            ],
        },
        hrdr_app::QuotaPool {
            id: "opus_weekly".to_string(),
            label: None,
            description: None,
            url: None,
            state: Some(hrdr_app::QuotaPoolState::Exhausted),
            meters: vec![hrdr_app::QuotaMeter {
                id: "weekly".to_string(),
                used: Some(100.0),
                limit: Some(100.0),
                unit: Some("requests".to_string()),
                status: Some(hrdr_app::QuotaMeterStatus::Exceeded),
                ..Default::default()
            }],
        },
        hrdr_app::QuotaPool {
            id: "extra_usage".to_string(),
            label: Some("Extra usage".to_string()),
            description: None,
            url: None,
            state: Some(hrdr_app::QuotaPoolState::Available),
            meters: vec![hrdr_app::QuotaMeter {
                id: "credits".to_string(),
                used: Some(12.5),
                limit: Some(50.0),
                unit: Some("USD".to_string()),
                status: Some(unknown_status),
                ..Default::default()
            }],
        },
        hrdr_app::QuotaPool {
            id: "opus_plan".to_string(),
            label: None,
            description: None,
            url: None,
            state: Some(hrdr_app::QuotaPoolState::Available),
            meters: vec![hrdr_app::QuotaMeter {
                id: "five_hour".to_string(),
                label: Some("5h opus".to_string()),
                used_pct: Some(90.0),
                ..Default::default()
            }],
        },
    ];

    h.type_str("/usage");
    h.press(KeyCode::Enter);
    h.app.on_turn_msg(TurnMsg::ProviderUsageRefreshed(vec![
        hrdr_app::ProviderUsageSnapshot {
            provider: "claude-acp".to_string(),
            auth_kind: hrdr_app::ProviderAuthKind::Acp,
            billing: hrdr_app::ProviderBilling::Acp {
                tier: Some("Max".to_string()),
                pools,
                billing: None,
                session_cost: std::collections::BTreeMap::new(),
            },
            weekly: hrdr_app::PeriodTotals::default(),
            monthly: hrdr_app::PeriodTotals::default(),
            source: hrdr_app::UsageSource::Acp,
            fetched_at: Some(future_reset.saturating_sub(7_500)),
            error: None,
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        },
    ]));
    let page = h.app.popup.as_ref().expect("usage popup").text.clone();
    let row = |start: &str| {
        page.lines()
            .find(|l| l.trim_start().starts_with(start))
            .unwrap_or_else(|| panic!("a row starting {start:?}:\n{page}"))
            .to_string()
    };
    assert!(page.contains("claude-acp (acp) · Max"), "{page}");
    assert_eq!(row("Plan"), "    Plan — Claude Max plan", "{page}");
    assert_eq!(row("https://"), "      https://claude.ai/settings/usage");
    let five_hour = row("5h");
    assert!(five_hour.contains("[████░░░░░░]  40%"), "{five_hour}");
    assert!(five_hour.contains("(resets in"), "{five_hour}");
    assert!(
        !five_hour.contains("· ok"),
        "ok is not called out: {five_hour}"
    );
    assert!(row("7d").ends_with("[█████████░]  85% · warning"), "{page}");
    assert_eq!(row("opus_weekly"), "    opus_weekly · exhausted", "{page}");
    assert!(
        row("weekly").ends_with("[██████████] 100% · 100/100 requests · exceeded"),
        "{page}"
    );
    let credits = row("credits");
    assert!(
        credits.ends_with("[███░░░░░░░]  25% · 12.50/50.00 USD"),
        "an unknown status is neutral: {credits}"
    );
    assert!(
        row("5h opus").ends_with("[█████████░]  90%"),
        "a meter whose id another pool already used is still listed:\n{page}"
    );
    assert_eq!(row("beta"), "    beta · unavailable", "{page}");
    assert!(page.contains("7d: $0.00"), "the ledger totals stay: {page}");

    let unicode_screen = h.render();
    assert!(
        unicode_screen.contains("[████░░░░░░]"),
        "unicode bars render:\n{unicode_screen}"
    );

    h.app.glyphs = hrdr_app::Glyphs::Ascii;
    h.press(KeyCode::Char('r'));
    let ascii_page = h.app.popup.as_ref().expect("usage popup").text.clone();
    assert!(ascii_page.contains("[####......]  40%"), "{ascii_page}");
    assert!(ascii_page.contains("[##########] 100%"), "{ascii_page}");
    assert!(
        !ascii_page.contains('█') && !ascii_page.contains('░'),
        "no Unicode bar blocks in ASCII mode:\n{ascii_page}"
    );
    let ascii_screen = h.render();
    assert!(
        ascii_screen.contains("[####......]"),
        "ASCII bars render:\n{ascii_screen}"
    );

    // The status bar shows the first two meters and the worst trouble of all,
    // leaving off the unavailable pool as hudr does.
    assert_eq!(
        h.app.focused_provider_usage_badge().as_deref(),
        Some("Max · 5h 40% 7d 85% · exhausted")
    );

    // The status-line `quota` map carries every meter with a share used, keyed
    // by meter id, or by `pool/meter` where an earlier pool took the id.
    let payload: serde_json::Value =
        serde_json::from_str(&super::statusline::payload_for(&h.app)).expect("valid JSON");
    let quota = payload["quota"].as_object().expect("a quota map");
    let keys: Vec<&str> = quota.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "beta_requests",
            "credits",
            "five_hour",
            "opus_plan/five_hour",
            "seven_day",
            "weekly"
        ]
    );
    assert_eq!(
        quota["five_hour"]["remaining_fraction"], 0.6,
        "the first pool to use a meter id keeps it bare"
    );
    let opus = quota["opus_plan/five_hour"]["remaining_fraction"]
        .as_f64()
        .expect("a fraction");
    assert!(
        (opus - 0.1).abs() < 1e-9,
        "the later pool's meter has a bucket of its own: {opus}"
    );
    assert_eq!(quota["weekly"]["remaining_fraction"], 0.0);
    assert_eq!(quota["credits"]["disabled"], false);
    assert_eq!(
        quota["beta_requests"]["disabled"], true,
        "a meter of an unavailable pool is disabled"
    );
}

/// Loopback Noise IK mock hub used by the remote-control hub command tests.
///
/// The test asks it to send signed commands and reads the session's
/// acknowledgements and streamed events back, without any HTTP server.
struct TestHub {
    addr: std::net::SocketAddr,
    public_key: String,
    noise_public_key: String,
    fingerprint: String,
    cmd_tx: mpsc::UnboundedSender<(String, hrdr_agent::hub::HubCommand)>,
    ack_rx: mpsc::UnboundedReceiver<(String, bool, Option<String>)>,
    event_rx: mpsc::UnboundedReceiver<hrdr_agent::hub::HubEventUpload>,
    registrations_rx: tokio::sync::watch::Receiver<Vec<hrdr_agent::hub::HubSessionRegistration>>,
    next_id: u32,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for TestHub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl TestHub {
    async fn start() -> Self {
        use hrdr_agent::hub::{
            HubFrame, SignedHubCommand, noise_accept_node, read_hub_frame, write_hub_frame,
        };
        use hrdr_agent::messaging::identity::{InstallKey, unix_now_secs};
        use std::time::Duration;

        let key = InstallKey::generate();
        let public_key = key.public_key_b64();
        let noise_public_key = key.noise_keypair().public_key_b64();
        let fingerprint = key.fingerprint();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (cmd_tx, mut cmd_rx) =
            mpsc::unbounded_channel::<(String, hrdr_agent::hub::HubCommand)>();
        let (ack_tx, ack_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (registrations_tx, registrations_rx) =
            tokio::sync::watch::channel::<Vec<hrdr_agent::hub::HubSessionRegistration>>(Vec::new());
        let noise_keypair = key.noise_keypair();
        let task_registrations_rx = registrations_rx.clone();
        let (accept_tx, mut accept_rx) = mpsc::unbounded_channel::<()>();

        let task = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept app connection");
            let (stream, _) =
                noise_accept_node(sock, &noise_keypair, |_| true, Duration::from_secs(10))
                    .await
                    .expect("accept Noise IK session");
            let (mut reader, mut writer) = stream.into_split();
            let reader_task = tokio::spawn(async move {
                loop {
                    match read_hub_frame(&mut reader, Duration::from_secs(60)).await {
                        Ok(HubFrame::Register(reg)) => {
                            registrations_tx.send_modify(|list| list.push(reg));
                            let _ = accept_tx.send(());
                        }
                        Ok(HubFrame::CommandAck {
                            request_id,
                            ok,
                            error,
                        }) => {
                            let _ = ack_tx.send((request_id, ok, error));
                        }
                        Ok(HubFrame::Event(env)) => {
                            let _ = event_tx.send(env);
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            });
            let mut reg_rx = task_registrations_rx;
            loop {
                tokio::select! {
                    accept = accept_rx.recv() => {
                        if accept.is_none() {
                            break;
                        }
                        if write_hub_frame(
                            &mut writer,
                            &HubFrame::RegisterAccepted,
                            Duration::from_secs(5),
                        )
                        .await
                        .is_err()
                        {
                            break;
                        }
                    }
                    maybe_cmd = cmd_rx.recv() => {
                        let Some((request_id, command)) = maybe_cmd else {
                            break;
                        };
                        let session = loop {
                            if let Some(session) = reg_rx
                                .borrow()
                                .last()
                                .map(|reg| reg.session_id.clone())
                            {
                                break session;
                            }
                            if reg_rx.changed().await.is_err() {
                                reader_task.abort();
                                return;
                            }
                        };
                        let signed = SignedHubCommand::new_signed(
                            &key,
                            request_id,
                            unix_now_secs(),
                            session,
                            command,
                        );
                        if write_hub_frame(
                            &mut writer,
                            &HubFrame::Command(signed),
                            Duration::from_secs(5),
                        )
                        .await
                        .is_err()
                        {
                            break;
                        }
                    }
                }
            }
            reader_task.abort();
        });

        Self {
            addr,
            public_key,
            noise_public_key,
            fingerprint,
            cmd_tx,
            ack_rx,
            event_rx,
            registrations_rx,
            next_id: 0,
            task,
        }
    }

    fn config(&self, auto_connect: bool) -> hrdr_agent::HubConfig {
        hrdr_agent::HubConfig {
            addr: Some(self.addr.to_string()),
            public_key: Some(self.public_key.clone()),
            noise_public_key: Some(self.noise_public_key.clone()),
            fingerprint: Some(self.fingerprint.clone()),
            auto_connect,
        }
    }

    fn configure(&self, app: &mut App) {
        app.cfg.hub = self.config(false);
    }

    fn send(&mut self, command: hrdr_agent::hub::HubCommand) -> String {
        self.next_id += 1;
        let request_id = format!("{:032x}", self.next_id);
        self.cmd_tx
            .send((request_id.clone(), command))
            .expect("hub command channel open");
        request_id
    }

    fn latest_registration(&self) -> Option<hrdr_agent::hub::HubSessionRegistration> {
        self.registrations_rx.borrow().last().cloned()
    }

    fn registration_count(&self) -> usize {
        self.registrations_rx.borrow().len()
    }

    async fn wait_registration(
        &mut self,
        pred: impl Fn(&hrdr_agent::hub::HubSessionRegistration) -> bool,
    ) -> hrdr_agent::hub::HubSessionRegistration {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let found = self
                    .registrations_rx
                    .borrow()
                    .iter()
                    .rev()
                    .find(|reg| pred(reg))
                    .cloned();
                if let Some(reg) = found {
                    return reg;
                }
                if self.registrations_rx.changed().await.is_err() {
                    panic!("hub registration channel closed");
                }
            }
        })
        .await
        .expect("hub saw matching session registration")
    }

    async fn wait_registered(&mut self) {
        let _ = self.wait_registration(|_| true).await;
    }

    async fn wait_registration_count(&mut self, count: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if self.registration_count() >= count {
                    return;
                }
                if self.registrations_rx.changed().await.is_err() {
                    panic!("hub registration channel closed");
                }
            }
        })
        .await
        .expect("hub saw expected number of registrations");
    }
}

async fn connect_to_test_hub(h: &mut Harness, hub: &mut TestHub) {
    use hrdr_agent::hub::HubConnectionStatus;

    hub.configure(&mut h.app);
    h.submit("/remote-control on").await;
    assert!(h.app.hub_client.is_some(), "hub client started");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if h.app
                .hub_client
                .as_ref()
                .is_some_and(|client| client.status() == HubConnectionStatus::Connected)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("hub client connected");
    hub.wait_registered().await;
}

/// Pump the TUI event loop until the hub receives the acknowledgement for
/// `request_id`, returning `(ok, error)`.
async fn pump_until_hub_ack(
    h: &mut Harness,
    hub: &mut TestHub,
    request_id: &str,
) -> (bool, Option<String>) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            tokio::select! {
                msg = h.rx.recv() => {
                    let msg = msg.expect("turn channel open");
                    h.app.on_turn_msg(msg);
                }
                ack = hub.ack_rx.recv() => {
                    let (id, ok, error) = ack.expect("hub ack channel open");
                    if id == request_id {
                        return (ok, error);
                    }
                }
            }
        }
    })
    .await
    .expect("command acknowledged within timeout")
}

/// Wait for a hub event upload whose event matches `pred`, discarding
/// unrelated uploads.
async fn wait_hub_event(
    hub: &mut TestHub,
    pred: impl Fn(&hrdr_agent::hub::HubEvent) -> bool,
) -> hrdr_agent::hub::HubEventUpload {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let upload = hub.event_rx.recv().await.expect("hub event channel open");
            if pred(&upload.event) {
                return upload;
            }
        }
    })
    .await
    .expect("expected hub event within timeout")
}

fn save_hub_test_session(base_url: &str, cwd: &str, name: &str) -> String {
    let saved = hrdr_app::SessionState {
        name: name.to_string(),
        cwd: cwd.to_string(),
        model: "local://test-model".parse().unwrap(),
        base_url: base_url.to_string(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("earlier prompt"),
            hrdr_agent::Message::assistant("earlier reply"),
        ],
        transcript: vec![Entry::user("earlier prompt")],
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&saved, true).unwrap().unwrap();
    let id = outcome.id.clone();
    drop(outcome);
    id
}

fn hub_test_app(
    base_url: String,
    cwd: std::path::PathBuf,
    hub: &TestHub,
    auto_connect: bool,
    auto_resume: bool,
    defer_startup_io: bool,
) -> App {
    let config = AgentConfig {
        base_url,
        model: "local://test-model".parse().unwrap(),
        cwd,
        sandbox: hrdr_tools::SandboxMode::None,
        hub: hub.config(auto_connect),
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume,
        ..Default::default()
    };
    App::new_with_options(config, ui, TEST_LOGO, false, defer_startup_io).unwrap()
}

async fn next_auto_resume_loaded(app: &mut App, rx: &mut mpsc::Receiver<TurnMsg>) -> TurnMsg {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let msg = rx.recv().await.expect("turn channel closed");
            match msg {
                msg @ TurnMsg::AutoResumeLoaded { .. } => return msg,
                other => app.on_turn_msg(other),
            }
        }
    })
    .await
    .expect("timed out waiting for AutoResumeLoaded")
}

#[tokio::test]
async fn deferred_auto_connect_waits_for_auto_resume_and_registers_resumed_session_only() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let cwd_str = cwd.display().to_string();
    let saved_id = save_hub_test_session(&mock.base_url, &cwd_str, "Resumed Hub Session");
    let mut hub = TestHub::start().await;
    let mut app = hub_test_app(mock.base_url.clone(), cwd, &hub, true, true, true);
    let mut rx = app.rx.take().expect("fresh app has its receiver");

    app.spawn_auto_resume();
    assert!(app.auto_resume_in_flight);
    app.spawn_auto_connect_hub();
    assert!(
        app.hub_client.is_none(),
        "auto-connect must not start the hub client while auto-resume is in flight"
    );
    assert!(app.deferred_hub_connect);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        hub.registration_count(),
        0,
        "no provisional registration may reach the hub before auto-resume settles"
    );

    let loaded = next_auto_resume_loaded(&mut app, &mut rx).await;
    assert!(
        app.hub_client.is_none(),
        "still deferred until AutoResumeLoaded is applied"
    );
    app.on_turn_msg(loaded);

    assert_eq!(app.state().id.as_deref(), Some(saved_id.as_str()));
    assert!(
        app.hub_client.is_some(),
        "deferred auto-connect must start once auto-resume settles"
    );
    hub.wait_registration(|reg| reg.session_id == saved_id)
        .await;
    let ids: Vec<String> = hub
        .registrations_rx
        .borrow()
        .iter()
        .map(|reg| reg.session_id.clone())
        .collect();
    assert!(
        ids.iter().all(|id| id == &saved_id),
        "hub must see only the resumed session id, got {ids:?}"
    );
    assert!(
        ids.iter().all(|id| !id.starts_with("new-")),
        "hub must never see a provisional session id, got {ids:?}"
    );
}

#[tokio::test]
async fn cancelled_auto_resume_still_runs_deferred_auto_connect() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![MockReply::Text("fresh reply".into())]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let cwd_str = cwd.display().to_string();
    let saved_id = save_hub_test_session(&mock.base_url, &cwd_str, "Old Session");
    let mut hub = TestHub::start().await;
    let mut app = hub_test_app(mock.base_url.clone(), cwd, &hub, true, true, true);
    let _rx = app.rx.take().expect("fresh app has its receiver");

    app.spawn_auto_resume();
    app.spawn_auto_connect_hub();
    assert!(app.hub_client.is_none());
    assert!(app.deferred_hub_connect);

    // Submitting input cancels the in-flight auto-resume and mints a fresh id.
    app.submit_input("fresh prompt".to_string());
    assert!(!app.auto_resume_in_flight);
    assert!(!app.deferred_hub_connect);
    assert!(
        app.hub_client.is_some(),
        "cancelling auto-resume must still run the deferred auto-connect"
    );
    let fresh_id = app
        .state()
        .id
        .clone()
        .expect("submit mints the fresh session id");
    assert_ne!(fresh_id, saved_id);
    assert!(!fresh_id.starts_with("new-"));

    hub.wait_registration(|reg| reg.session_id == fresh_id)
        .await;
    let ids: Vec<String> = hub
        .registrations_rx
        .borrow()
        .iter()
        .map(|reg| reg.session_id.clone())
        .collect();
    assert!(
        ids.iter().all(|id| id == &fresh_id),
        "hub must see only the fresh session id, got {ids:?}"
    );
    if app.running() {
        app.cancel_turn();
    }
}

#[tokio::test]
async fn pending_auto_resume_cancelled_by_new_still_runs_deferred_auto_connect() {
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let mut hub = TestHub::start().await;
    let cwd = cwd_dir.path().to_path_buf();
    let mut app = hub_test_app(mock.base_url.clone(), cwd, &hub, true, true, true);

    assert!(app.pending_auto_resume);
    app.spawn_auto_connect_hub();
    assert!(app.hub_client.is_none());
    assert!(app.deferred_hub_connect);

    app.submit_input("/new".to_string());
    assert!(!app.pending_auto_resume);
    assert!(!app.deferred_hub_connect);
    assert!(
        app.hub_client.is_some(),
        "/new cancelling a pending auto-resume must still run the deferred auto-connect"
    );
    let provisional = super::messaging::provisional_session_id();
    hub.wait_registration(|reg| reg.session_id == provisional)
        .await;
    let ids: Vec<String> = hub
        .registrations_rx
        .borrow()
        .iter()
        .map(|reg| reg.session_id.clone())
        .collect();
    assert!(
        ids.iter().all(|id| id == &provisional),
        "hub must see only the fresh provisional session id, got {ids:?}"
    );
}

#[tokio::test]
async fn auto_connect_without_auto_resume_connects_immediately() {
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let mut hub = TestHub::start().await;
    let app = hub_test_app(
        mock.base_url.clone(),
        cwd_dir.path().to_path_buf(),
        &hub,
        true,
        false,
        false,
    );

    assert!(
        app.hub_client.is_some(),
        "auto-connect with auto-resume disabled starts immediately"
    );
    hub.wait_registered().await;
}

#[tokio::test]
async fn synchronous_auto_resume_connects_hub_with_resumed_session_immediately() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let cwd_str = cwd.display().to_string();
    let saved_id = save_hub_test_session(&mock.base_url, &cwd_str, "Sync Resumed Session");
    let mut hub = TestHub::start().await;
    let app = hub_test_app(mock.base_url.clone(), cwd, &hub, true, true, false);

    assert_eq!(app.state().id.as_deref(), Some(saved_id.as_str()));
    assert!(
        app.hub_client.is_some(),
        "auto-connect starts immediately after synchronous auto-resume"
    );
    hub.wait_registration(|reg| reg.session_id == saved_id)
        .await;
    let ids: Vec<String> = hub
        .registrations_rx
        .borrow()
        .iter()
        .map(|reg| reg.session_id.clone())
        .collect();
    assert!(
        ids.iter().all(|id| id == &saved_id),
        "synchronous resume must register only the resumed id, got {ids:?}"
    );
}

#[tokio::test]
async fn remote_control_on_defers_connect_while_auto_resume_is_in_flight() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let cwd_str = cwd.display().to_string();
    let saved_id = save_hub_test_session(&mock.base_url, &cwd_str, "Manual Hub Session");
    let mut hub = TestHub::start().await;
    let mut app = hub_test_app(mock.base_url.clone(), cwd, &hub, false, true, true);
    let mut rx = app.rx.take().expect("fresh app has its receiver");

    app.spawn_auto_resume();
    assert!(app.auto_resume_in_flight);
    app.submit_input("/remote-control on".to_string());
    assert!(
        app.hub_client.is_none(),
        "manual /remote-control on must not connect while auto-resume is in flight"
    );
    assert!(app.deferred_hub_connect);
    assert!(app.auto_resume_in_flight);

    let addr = app.cfg.hub.addr.clone().expect("hub addr");
    let fp = app
        .cfg
        .hub
        .effective_fingerprint()
        .expect("hub fingerprint");
    app.submit_input("/remote-control status".to_string());
    let status = app.toasts.last_body().unwrap_or_default().to_string();
    assert!(
        status.contains("waiting for auto-resume to settle before connecting"),
        "status must report the deferred connect, got: {status}"
    );
    assert!(
        status.contains(&addr) && status.contains(&fp),
        "status must still include addr and fingerprint, got: {status}"
    );

    let loaded = next_auto_resume_loaded(&mut app, &mut rx).await;
    app.on_turn_msg(loaded);
    assert_eq!(app.state().id.as_deref(), Some(saved_id.as_str()));
    assert!(
        app.hub_client.is_some(),
        "deferred manual connect runs once auto-resume settles"
    );
    hub.wait_registration(|reg| reg.session_id == saved_id)
        .await;
    let ids: Vec<String> = hub
        .registrations_rx
        .borrow()
        .iter()
        .map(|reg| reg.session_id.clone())
        .collect();
    assert!(
        ids.iter().all(|id| id == &saved_id),
        "deferred manual connect must register only the resumed id, got {ids:?}"
    );
}

#[tokio::test]
async fn explicit_resume_settles_deferred_auto_connect_with_resumed_session() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let cwd_str = cwd.display().to_string();
    let saved_id = save_hub_test_session(&mock.base_url, &cwd_str, "Explicit Resume Session");
    let mut hub = TestHub::start().await;
    let mut app = hub_test_app(mock.base_url.clone(), cwd, &hub, true, true, true);

    assert!(app.pending_auto_resume);
    app.spawn_auto_connect_hub();
    assert!(app.hub_client.is_none());
    assert!(app.deferred_hub_connect);

    app.submit_input(format!("/resume {saved_id}"));
    assert!(!app.pending_auto_resume);
    assert!(!app.deferred_hub_connect);
    assert_eq!(app.state().id.as_deref(), Some(saved_id.as_str()));
    assert!(
        app.hub_client.is_some(),
        "explicit /resume cancelling auto-resume must run the deferred auto-connect"
    );
    hub.wait_registration(|reg| reg.session_id == saved_id)
        .await;
    let ids: Vec<String> = hub
        .registrations_rx
        .borrow()
        .iter()
        .map(|reg| reg.session_id.clone())
        .collect();
    assert!(
        ids.iter().all(|id| id == &saved_id),
        "explicit /resume must register only the resumed id, got {ids:?}"
    );
}

#[tokio::test]
async fn fork_settles_deferred_auto_connect_with_forked_session() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let cwd_str = cwd.display().to_string();
    let saved = hrdr_app::SessionState {
        name: "Fork Source Session".to_string(),
        cwd: cwd_str.clone(),
        model: "local://test-model".parse().unwrap(),
        base_url: mock.base_url.clone(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("fork me"),
            hrdr_agent::Message::assistant("forked reply"),
        ],
        transcript: vec![Entry::user("fork me")],
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&saved, true).unwrap().unwrap();
    let source_id = outcome.id.clone();
    let _source_lock = outcome
        .open_lock
        .expect("saved source session takes an open-lock");
    let path = hrdr_app::session_file_path(&cwd_str, &source_id);
    let mut hub = TestHub::start().await;
    let mut app = hub_test_app(mock.base_url.clone(), cwd, &hub, true, true, true);

    assert!(app.pending_auto_resume);
    app.spawn_auto_connect_hub();
    assert!(app.hub_client.is_none());
    assert!(app.deferred_hub_connect);

    // Arm the busy-resume fork offer, then accept it with `f`: the fork must
    // cancel the pending auto-resume and settle the deferred hub connect.
    app.pending_fork = Some((source_id.clone(), path));
    let _ = app.on_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::empty()));
    assert!(app.pending_fork.is_none());
    assert!(!app.pending_auto_resume);
    assert!(!app.deferred_hub_connect);
    let fork_id = app
        .state()
        .id
        .clone()
        .expect("fork becomes the active session");
    assert_ne!(fork_id, source_id);
    assert!(!fork_id.starts_with("new-"));
    assert!(
        app.hub_client.is_some(),
        "fork must settle the deferred auto-connect"
    );
    hub.wait_registration(|reg| reg.session_id == fork_id).await;
    let ids: Vec<String> = hub
        .registrations_rx
        .borrow()
        .iter()
        .map(|reg| reg.session_id.clone())
        .collect();
    assert!(
        ids.iter().all(|id| id == &fork_id),
        "fork must register only the forked session id, got {ids:?}"
    );
}

#[tokio::test]
async fn remote_control_off_cancels_deferred_connect_and_never_connects() {
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let hub = TestHub::start().await;
    let cwd = cwd_dir.path().to_path_buf();
    let mut app = hub_test_app(mock.base_url.clone(), cwd, &hub, true, true, true);
    let mut rx = app.rx.take().expect("fresh app has its receiver");

    assert!(app.pending_auto_resume);
    app.spawn_auto_connect_hub();
    assert!(app.hub_client.is_none());
    assert!(app.deferred_hub_connect);

    app.submit_input("/remote-control off".to_string());
    assert!(!app.deferred_hub_connect);
    assert!(app.hub_client.is_none());
    app.submit_input("/remote-control status".to_string());
    let status = app.toasts.last_body().unwrap_or_default();
    assert!(
        status.starts_with("remote-control: off"),
        "status after off must report off, got: {status}"
    );

    app.spawn_auto_resume();
    let loaded = next_auto_resume_loaded(&mut app, &mut rx).await;
    app.on_turn_msg(loaded);
    assert!(
        app.hub_client.is_none(),
        "/remote-control off must cancel the deferred connect across auto-resume settlement"
    );
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        hub.registration_count(),
        0,
        "cancelled deferred connect must never register on the hub"
    );
}

#[tokio::test]
async fn invalid_hub_config_reports_error_immediately_during_auto_resume() {
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let hub = TestHub::start().await;
    let cwd = cwd_dir.path().to_path_buf();
    let mut app = hub_test_app(mock.base_url.clone(), cwd, &hub, false, true, true);
    app.cfg.hub = hrdr_agent::HubConfig::default();

    assert!(app.pending_auto_resume);
    app.submit_input("/remote-control on".to_string());
    assert!(app.pending_auto_resume);
    assert!(
        !app.deferred_hub_connect,
        "invalid hub config must not arm a deferred connect"
    );
    assert!(app.hub_client.is_none());
    let body = app.toasts.last_body().unwrap_or_default();
    assert!(
        body.contains("remote-control not configured"),
        "invalid hub config must report its error immediately, got: {body}"
    );
}

fn install_png_clipboard(h: &mut Harness) {
    let m = mock_clipboard(hjkl_clipboard::Capabilities::all());
    m.preset_available(
        hjkl_clipboard::Selection::Clipboard,
        Ok(vec![hjkl_clipboard::MimeType::Png]),
    );
    m.preset_get(
        hjkl_clipboard::Selection::Clipboard,
        hjkl_clipboard::MimeType::Png,
        Ok(png_bytes(64)),
    );
    h.app.clipboard = Some(hjkl_clipboard::Clipboard::with_backend(Box::new(m)));
}

#[tokio::test]
async fn remote_control_command_toggles_status_and_executes_verified_hub_prompt_and_cancel() {
    use hrdr_agent::hub::{
        HubCommand, HubConnectionStatus, HubEvent, HubFrame, SignedHubCommand, noise_accept_node,
    };
    use hrdr_agent::messaging::identity::{InstallKey, unix_now_secs};
    use std::time::Duration;

    let mut h = Harness::new(vec![
        MockReply::Text("remote ok".to_string()),
        MockReply::ToolCall {
            name: "slow_marker".to_string(),
            args: "{}".to_string(),
        },
    ])
    .await;
    let marker = h._tmp.path().join("remote-cancel-marker");
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowMarkerTool {
                marker,
                delay: Duration::from_secs(30),
            })),
        "the test tool is registered on the main agent"
    );

    // 1. Unconfigured `/remote-control status` and `/remote-control on` stay off.
    h.submit("/remote-control status").await;
    assert!(h.app.hub_client.is_none());
    h.submit("/remote-control on").await;
    assert!(h.app.hub_client.is_none());

    // 2. Spin up a loopback Noise IK mock hub and configure `[hub]`.
    let hub_key = InstallKey::generate();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    h.app.cfg.hub = hrdr_agent::HubConfig {
        addr: Some(addr.to_string()),
        public_key: Some(hub_key.public_key_b64()),
        noise_public_key: Some(hub_key.noise_keypair().public_key_b64()),
        fingerprint: Some(hub_key.fingerprint()),
        auto_connect: false,
    };

    let (send_prompt_tx, send_prompt_rx) = tokio::sync::oneshot::channel::<()>();
    let (got_text_tx, got_text_rx) = tokio::sync::oneshot::channel::<String>();
    let (send_cancel_tx, send_cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let (cancel_ack_tx, cancel_ack_rx) = tokio::sync::oneshot::channel::<bool>();

    let server = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let (mut stream, _remote_static) = noise_accept_node(
            sock,
            &hub_key.noise_keypair(),
            |_| true,
            Duration::from_secs(5),
        )
        .await
        .unwrap();

        let reg_frame = stream.read_frame(Duration::from_secs(5)).await.unwrap();
        let mut session_id = match reg_frame {
            HubFrame::Register(reg) => reg.session_id,
            other => panic!("expected Register frame, got {other:?}"),
        };
        stream
            .write_frame(&HubFrame::RegisterAccepted, Duration::from_secs(5))
            .await
            .unwrap();

        // Wait until the test finishes `/remote-control status` before sending
        // the hub Prompt command, draining any incoming frames until then.
        let mut send_prompt_rx = send_prompt_rx;
        loop {
            tokio::select! {
                _ = &mut send_prompt_rx => break,
                frame = stream.read_frame(Duration::from_secs(10)) => {
                    if let Ok(HubFrame::Register(reg)) = frame {
                        session_id = reg.session_id;
                    }
                }
            }
        }

        // Send verified Prompt command.
        let prompt_cmd = SignedHubCommand::new_signed(
            &hub_key,
            "11111111111111111111111111111111",
            unix_now_secs(),
            &session_id,
            HubCommand::Prompt {
                text: "hello from hub".to_string(),
            },
        );
        stream
            .write_frame(&HubFrame::Command(prompt_cmd), Duration::from_secs(5))
            .await
            .unwrap();

        // Collect frames until we see both CommandAck(ok) and the streamed TextDelta.
        let mut saw_ack = false;
        let mut streamed_text = String::new();
        while !(saw_ack && streamed_text.contains("remote ok")) {
            match stream.read_frame(Duration::from_secs(10)).await.unwrap() {
                HubFrame::Register(reg) => {
                    session_id = reg.session_id;
                }
                HubFrame::CommandAck { request_id, ok, .. }
                    if request_id == "11111111111111111111111111111111" =>
                {
                    assert!(ok);
                    saw_ack = true;
                }
                HubFrame::Event(env) => {
                    if let HubEvent::TextDelta { text } = env.event {
                        streamed_text.push_str(&text);
                    }
                }
                _ => {}
            }
        }
        let _ = got_text_tx.send(streamed_text);

        // Wait until the test signals that a second (long-running) turn has started,
        // draining any registration/event frames until then.
        let mut send_cancel_rx = send_cancel_rx;
        loop {
            tokio::select! {
                _ = &mut send_cancel_rx => break,
                frame = stream.read_frame(Duration::from_secs(10)) => {
                    if let Ok(HubFrame::Register(reg)) = frame {
                        session_id = reg.session_id;
                    }
                }
            }
        }

        // Send verified Cancel command.
        let cancel_cmd = SignedHubCommand::new_signed(
            &hub_key,
            "22222222222222222222222222222222",
            unix_now_secs(),
            &session_id,
            HubCommand::Cancel,
        );
        stream
            .write_frame(&HubFrame::Command(cancel_cmd), Duration::from_secs(5))
            .await
            .unwrap();

        loop {
            match stream.read_frame(Duration::from_secs(10)).await.unwrap() {
                HubFrame::CommandAck { request_id, ok, .. }
                    if request_id == "22222222222222222222222222222222" =>
                {
                    let _ = cancel_ack_tx.send(ok);
                    break;
                }
                _ => {}
            }
        }
    });

    // 3. `/remote-control on` connects and `/remote-control status` reports connected.
    h.submit("/remote-control on").await;
    assert!(h.app.hub_client.is_some());

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if h.app
                .hub_client
                .as_ref()
                .is_some_and(|c| c.status() == HubConnectionStatus::Connected)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("TUI hub client should connect");

    h.submit("/remote-control status").await;

    // 4. Signal the mock hub to send Prompt, then pump the TUI event loop so
    //    the hub's Prompt command executes and finishes.
    let _ = send_prompt_tx.send(());
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let msg = h.rx.recv().await.expect("turn channel open");
            let done = matches!(msg, TurnMsg::Done(_));
            h.app.on_turn_msg(msg);
            if done {
                break;
            }
        }
    })
    .await
    .expect("hub-initiated prompt turn should finish");

    let hub_seen = tokio::time::timeout(Duration::from_secs(5), got_text_rx)
        .await
        .expect("hub should receive streamed text")
        .unwrap();
    assert!(hub_seen.contains("remote ok"), "hub saw: {hub_seen:?}");

    let screen = h.render();
    assert!(
        screen.contains("hello from hub"),
        "prompt missing from transcript:\n{screen}"
    );
    assert!(
        screen.contains("remote ok"),
        "reply missing from transcript:\n{screen}"
    );

    // 5. Launch a long-running tool turn, then cancel it via verified HubCommand::Cancel.
    h.type_str("run long sleep");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_marker").await;
    assert!(h.app.running());

    let _ = send_cancel_tx.send(());
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if !h.app.running() && h.app.turn_handle.is_none() {
                break;
            }
            if let Ok(msg) = tokio::time::timeout(Duration::from_millis(50), h.rx.recv()).await
                && let Some(msg) = msg
            {
                h.app.on_turn_msg(msg);
            }
        }
    })
    .await
    .expect("hub Cancel command should cancel the active turn");

    assert!(
        tokio::time::timeout(Duration::from_secs(5), cancel_ack_rx)
            .await
            .expect("cancel ack")
            .unwrap()
    );
    server.await.unwrap();

    // 6. `/remote-control off` disconnects cleanly.
    h.submit("/remote-control off").await;
    assert!(h.app.hub_client.is_none());
}

#[tokio::test]
async fn hub_prompt_routes_like_local_input_and_preserves_draft_and_attachments() {
    use hrdr_agent::hub::HubCommand;

    let mut h = Harness::new(vec![MockReply::Text("remote reply".to_string())]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    install_png_clipboard(&mut h);
    h.app.editor.set_content("local draft");
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1);
    h.app.history.record("local history anchor");

    let req = hub.send(HubCommand::Prompt {
        text: "hello from hub".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "prompt accepted: {err:?}");
    h.pump().await;
    assert_eq!(
        h.app.history.recall_prev(""),
        Some("local history anchor".to_string()),
        "remote prompt must not record local history"
    );
    assert_eq!(h.app.editor.content().trim(), "local draft");
    assert_eq!(h.app.pending_attachments.len(), 1);
    let bodies = h._mock.bodies();
    assert!(
        bodies[0].contains("hello from hub"),
        "remote prompt reached model: {}",
        bodies[0]
    );
    assert!(
        !bodies[0].contains("local draft"),
        "remote prompt must not consume the local draft: {}",
        bodies[0]
    );
    assert!(h.render().contains("remote reply"));

    // Empty input and malformed slash input fail the acknowledgement.
    let req = hub.send(HubCommand::Prompt {
        text: "   ".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(!ok, "empty prompt must be rejected");
    assert!(err.is_some());
    let req = hub.send(HubCommand::Prompt {
        text: "/definitely-not-a-command".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(!ok, "unknown slash command must be rejected");
    assert!(err.unwrap_or_default().contains("unknown command"));

    // Slash commands route locally without touching the composer.
    let req = hub.send(HubCommand::Prompt {
        text: "/help".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "slash prompt accepted: {err:?}");
    assert_eq!(h.app.editor.content().trim(), "local draft");
    assert_eq!(h.app.pending_attachments.len(), 1);

    // `!command` routes to the user shell, still leaving draft/attachments alone.
    if !no_user_shell() {
        let req = hub.send(HubCommand::Prompt {
            text: "!sleep 30".to_string(),
        });
        let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
        assert!(ok, "shell prompt accepted: {err:?}");
        assert!(
            h.app.user_shell.is_some(),
            "hub !command started user shell"
        );
        assert_eq!(h.app.editor.content().trim(), "local draft");
        assert_eq!(h.app.pending_attachments.len(), 1);
        let req = hub.send(HubCommand::Cancel);
        let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
        assert!(ok, "cancel accepted: {err:?}");
        assert!(h.app.user_shell.is_none(), "remote cancel stopped !command");
    }
}

#[tokio::test]
async fn hub_prompt_while_running_is_delivered_at_the_next_round_boundary() {
    use hrdr_agent::hub::HubCommand;
    use std::time::Duration;

    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "slow_marker".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("queued reply".to_string()),
    ])
    .await;
    let marker = h._tmp.path().join("hub-queue-marker");
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowMarkerTool {
                marker,
                delay: Duration::from_millis(500),
            }))
    );
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    h.type_str("start slow");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_marker").await;
    assert!(h.app.running());

    let req = hub.send(HubCommand::Prompt {
        text: "queued from hub".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "busy prompt queued: {err:?}");
    assert!(
        h.app
            .pending()
            .iter()
            .any(|msg| msg.contains("queued from hub")),
        "queued prompt waiting on the mailbox: {:?}",
        h.app.pending()
    );
    h.pump().await;
    let bodies = h._mock.bodies();
    assert_eq!(
        bodies.len(),
        2,
        "the queued prompt joined the running turn instead of starting its own"
    );
    let tool_result = bodies[1]
        .find("wrote the marker")
        .expect("second request carries the tool round's result");
    let prompt = bodies[1]
        .find("queued from hub")
        .expect("second request carries the queued prompt");
    assert!(
        tool_result < prompt,
        "the prompt went in after the tool round, at the round boundary: {}",
        bodies[1]
    );
    assert!(h.render().contains("queued reply"));
}

#[tokio::test]
async fn hub_prompt_starts_an_idle_turn_and_queues_while_busy_without_touching_composer() {
    use hrdr_agent::hub::HubCommand;
    use std::time::Duration;

    let mut h = Harness::new(vec![
        MockReply::Text("idle reply".to_string()),
        MockReply::Text("after compaction reply".to_string()),
        MockReply::ToolCall {
            name: "slow_marker".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("queued reply".to_string()),
    ])
    .await;
    let marker = h._tmp.path().join("hub-prompt-marker");
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowMarkerTool {
                marker,
                delay: Duration::from_millis(500),
            }))
    );
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    // Idle: the prompt starts a turn, leaving the local draft/attachments alone.
    install_png_clipboard(&mut h);
    h.app.editor.set_content("local draft");
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1);
    let req = hub.send(HubCommand::Prompt {
        text: "idle prompt".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "idle prompt accepted: {err:?}");
    h.pump().await;
    assert!(!h.app.running());
    let bodies = h._mock.bodies();
    assert_eq!(bodies.len(), 1, "the idle prompt ran one turn");
    assert!(
        bodies[0].contains("idle prompt"),
        "idle prompt started a turn: {}",
        bodies[0]
    );
    assert!(h.render().contains("idle reply"));
    assert_eq!(h.app.editor.content().trim(), "local draft");
    assert_eq!(h.app.pending_attachments.len(), 1);

    // Compacting: the prompt waits on the mailbox rather than being refused, and
    // the real `TurnMsg::Compacted` handler relaunches it once the pass lands.
    // The pass itself is simulated with the registry state a `/compact` holds
    // (`spawn_compaction_for`'s `begin_turn`, `CompactingGuard`'s flag); the
    // handler and the relaunched turn are the production paths.
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.app
        .registry
        .update(hrdr_agent::MAIN_KEY, |entry| entry.compacting = true);
    let req = hub.send(HubCommand::Prompt {
        text: "compacting prompt".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "prompt while compacting accepted: {err:?}");
    assert!(
        h.app
            .pending()
            .iter()
            .any(|msg| msg.contains("compacting prompt")),
        "prompt while compacting waits on the mailbox: {:?}",
        h.app.pending()
    );
    assert_eq!(
        h._mock.bodies().len(),
        1,
        "nothing is sent while compacting"
    );
    assert_eq!(h.app.editor.content().trim(), "local draft");
    assert_eq!(h.app.pending_attachments.len(), 1);
    // The guard drops before the task reports, as in `run_compaction`.
    h.app
        .registry
        .update(hrdr_agent::MAIN_KEY, |entry| entry.compacting = false);
    h.app.on_turn_msg(TurnMsg::Compacted(
        hrdr_app::PaneId::MAIN,
        Ok(hrdr_agent::CompactionReport {
            reason: hrdr_agent::CompactionReason::UserRequested,
            before: 3,
            after: 3,
            context_after: 0,
            prompt_tokens: 0,
            cached_prompt_tokens: None,
            output_tokens: 0,
            cost_usd: None,
            stage: hrdr_agent::ShrinkStage::Full,
            attempts: 0,
        }),
    ));
    assert!(h.app.running(), "the queued prompt relaunched a turn");
    h.pump().await;
    let bodies = h._mock.bodies();
    assert_eq!(bodies.len(), 2, "one turn ran for the queued prompt");
    assert!(
        bodies[1].contains("compacting prompt"),
        "the prompt queued during compaction opened the relaunched turn: {}",
        bodies[1]
    );
    assert!(h.render().contains("after compaction reply"));
    assert!(!h.app.running());

    // A local turn that runs a slow tool, for the running case below.
    h.app.editor.set_content("");
    h.app.pending_attachments.clear();
    h.type_str("start slow");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_marker").await;

    // Running: a local draft and attachment placed mid-turn survive the prompt.
    h.app.editor.set_content("keep draft");
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1);
    let req = hub.send(HubCommand::Prompt {
        text: "while running".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "prompt while running accepted: {err:?}");
    h.pump().await;
    let bodies = h._mock.bodies();
    assert!(bodies.len() >= 4);
    assert!(
        bodies[3].contains("while running"),
        "the running prompt reached the next model request: {}",
        bodies[3]
    );
    assert_eq!(h.app.editor.content().trim(), "keep draft");
    assert_eq!(h.app.pending_attachments.len(), 1);
    assert!(h.render().contains("queued reply"));
}

#[tokio::test]
async fn hub_cancel_stops_model_and_shell_discards_queue_and_preserves_composer() {
    use hrdr_agent::hub::{HubCommand, HubEvent};
    use std::time::Duration;

    let mut h = Harness::new(vec![MockReply::ToolCall {
        name: "slow_marker".to_string(),
        args: "{}".to_string(),
    }])
    .await;
    let marker = h._tmp.path().join("hub-cancel-marker");
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowMarkerTool {
                marker,
                delay: Duration::from_secs(30),
            }))
    );
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    let has_shell = !no_user_shell();
    if has_shell {
        h.type_str("!sleep 30");
        h.press(KeyCode::Enter);
        assert!(
            h.app.user_shell.is_some(),
            "user shell started before the turn"
        );
    }

    h.type_str("start slow");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_marker").await;
    assert!(h.app.running());

    install_png_clipboard(&mut h);
    h.app.editor.set_content("keep draft");
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1);

    let req = hub.send(HubCommand::Prompt {
        text: "queued discard".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "queued prompt accepted: {err:?}");
    assert_eq!(h.app.pending().len(), 1);

    let req = hub.send(HubCommand::Cancel);
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "remote cancel acked: {err:?}");
    assert!(!h.app.running(), "model turn stopped");
    assert!(h.app.turn_handle.is_none());
    assert!(h.app.pending().is_empty(), "queued prompt discarded");
    if has_shell {
        assert!(h.app.user_shell.is_none(), "user !command cancelled");
    }
    assert_eq!(h.app.editor.content().trim(), "keep draft");
    assert_eq!(h.app.pending_attachments.len(), 1);
    assert!(
        h.app.transcript().iter().any(|entry| {
            matches!(
                &entry.kind,
                EntryKind::System(msg)
                    if msg.contains("[cancelled · 1 queued message(s) discarded]")
            )
        }),
        "transcript carries the cancellation summary"
    );
    let notice = wait_hub_event(&mut hub, |event| {
        matches!(event, HubEvent::Notice { message } if message.contains("cancelled active model turn"))
    })
    .await;
    let HubEvent::Notice { message } = notice.event else {
        unreachable!();
    };
    assert!(
        message.contains("discarded 1 queued message(s)"),
        "notice names discarded queue: {message}"
    );
    if has_shell {
        assert!(
            message.contains("cancelled running !command"),
            "notice names the cancelled shell command: {message}"
        );
    }

    // Queued-only cancellation discards pending envelopes without restoring them,
    // counting human and peer messages separately in the Notice.
    let status = h.app.registry.enqueue(
        hrdr_agent::MAIN_KEY,
        hrdr_agent::Envelope::user(hrdr_agent::Steer::plain("orphan queued")),
    );
    assert_eq!(status, hrdr_agent::messaging::SendStatus::Accepted);
    let status = h
        .app
        .registry
        .enqueue(hrdr_agent::MAIN_KEY, queued_peer("orphan peer"));
    assert_eq!(status, hrdr_agent::messaging::SendStatus::Accepted);
    assert_eq!(h.app.pending().len(), 2);
    let req = hub.send(HubCommand::Cancel);
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "queued-only cancel acked: {err:?}");
    assert!(h.app.pending().is_empty());
    assert_eq!(h.app.editor.content().trim(), "keep draft");
    assert_eq!(h.app.pending_attachments.len(), 1);
    let notice = wait_hub_event(&mut hub, |event| {
        matches!(event, HubEvent::Notice { message } if message.contains("discarded 1 queued message(s)"))
    })
    .await;
    let HubEvent::Notice { message } = notice.event else {
        unreachable!();
    };
    assert!(
        message.contains("discarded 1 queued message(s)"),
        "notice names one discarded human message: {message}"
    );
    assert!(
        message.contains("discarded 1 queued peer message(s)"),
        "notice names one discarded peer message: {message}"
    );
    assert!(
        !message.contains("discarded 2 queued message(s)"),
        "notice must not fold peers into the human count: {message}"
    );

    // Idle Cancel with nothing active or queued is an ok no-op.
    while hub.event_rx.try_recv().is_ok() {}
    let entries_before = h.app.transcript().len();
    let req = hub.send(HubCommand::Cancel);
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "idle cancel acked ok: {err:?}");
    assert_eq!(h.app.transcript().len(), entries_before);
    assert!(
        tokio::time::timeout(Duration::from_millis(200), hub.event_rx.recv())
            .await
            .is_err(),
        "idle cancel emits no summary notice"
    );
    assert!(
        matches!(
            h.app.cancel_user_shell(),
            super::UserShellCancelOutcome::Noop
        ),
        "cancelling a finished/absent !command reports Noop"
    );
}

#[tokio::test]
async fn hub_prompt_rejects_slash_paste_without_mutating_local_composer() {
    use hrdr_agent::hub::HubCommand;

    let mut h = Harness::new(vec![]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    install_png_clipboard(&mut h);
    h.app.editor.set_content("local draft");
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1);

    // Put text on the clipboard that `/paste` would insert locally.
    let m = mock_clipboard(hjkl_clipboard::Capabilities::all());
    m.preset_available(
        hjkl_clipboard::Selection::Clipboard,
        Ok(vec![hjkl_clipboard::MimeType::Text]),
    );
    m.preset_get(
        hjkl_clipboard::Selection::Clipboard,
        hjkl_clipboard::MimeType::Text,
        Ok(b"pasted words".to_vec()),
    );
    h.app.clipboard = Some(hjkl_clipboard::Clipboard::with_backend(Box::new(m)));

    let req = hub.send(HubCommand::Prompt {
        text: "/paste".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(!ok, "remote /paste must be rejected");
    assert!(
        err.unwrap_or_default().contains("/paste"),
        "error names the rejected command"
    );
    assert_eq!(h.app.editor.content().trim(), "local draft");
    assert!(
        !h.app.editor.content().contains("pasted words"),
        "remote /paste must not paste into the local composer: {:?}",
        h.app.editor.content()
    );
    assert_eq!(h.app.pending_attachments.len(), 1);
}

#[tokio::test]
async fn hub_prompt_acp_slash_while_running_preserves_pending_attachments() {
    use hrdr_agent::hub::HubCommand;
    use std::time::Duration;

    let mut h = Harness::new(vec![MockReply::ToolCall {
        name: "slow_marker".to_string(),
        args: "{}".to_string(),
    }])
    .await;
    let marker = h._tmp.path().join("hub-acp-marker");
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowMarkerTool {
                marker,
                delay: Duration::from_secs(30),
            }))
    );
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    h.type_str("start slow");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_marker").await;

    install_png_clipboard(&mut h);
    h.app.editor.set_content("local draft");
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1);

    // The running turn holds the agent lock, so /acp accepts and queues the
    // forwarded command; it must not take the local pending attachment.
    let req = hub.send(HubCommand::Prompt {
        text: "/acp plan".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "busy /acp accepted: {err:?}");
    assert!(
        h.app
            .pending()
            .iter()
            .any(|message| message.contains("/plan")),
        "forwarded ACP command queued: {:?}",
        h.app.pending()
    );
    assert_eq!(h.app.editor.content().trim(), "local draft");
    assert_eq!(
        h.app.pending_attachments.len(),
        1,
        "remote /acp must not consume the local pending attachment"
    );

    let req = hub.send(HubCommand::Cancel);
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "cancel accepted: {err:?}");
    assert_eq!(h.app.editor.content().trim(), "local draft");
    assert_eq!(h.app.pending_attachments.len(), 1);
}

#[tokio::test]
async fn hub_prompt_quit_words_discard_queued_prompts_without_restoring_composer() {
    use hrdr_agent::hub::HubCommand;

    for quit in ["/exit", "quit"] {
        let mut h = Harness::new(vec![]).await;
        let mut hub = TestHub::start().await;
        connect_to_test_hub(&mut h, &mut hub).await;

        h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
        install_png_clipboard(&mut h);
        h.app.editor.set_content("keep draft");
        h.ctrl(']');
        assert_eq!(h.app.pending_attachments.len(), 1);

        let req = hub.send(HubCommand::Prompt {
            text: "queued before quit".to_string(),
        });
        let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
        assert!(ok, "queued prompt accepted before {quit}: {err:?}");
        assert_eq!(h.app.pending().len(), 1);

        let req = hub.send(HubCommand::Prompt {
            text: quit.to_string(),
        });
        let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
        assert!(ok, "remote quit {quit} accepted: {err:?}");
        assert!(h.app.should_quit, "{quit} requests quit");
        assert!(h.app.pending().is_empty(), "{quit} discards queued prompts");
        assert_eq!(
            h.app.editor.content().trim(),
            "keep draft",
            "{quit} must not restore queued prompts into the local composer"
        );
        assert_eq!(h.app.pending_attachments.len(), 1);
    }
}

#[tokio::test]
async fn hub_prompt_new_and_clear_discard_queued_prompts_without_mutating_composer() {
    use hrdr_agent::hub::HubCommand;

    for cmd in ["/new", "/clear"] {
        let mut h = Harness::new(vec![]).await;
        let mut hub = TestHub::start().await;
        connect_to_test_hub(&mut h, &mut hub).await;

        h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
        install_png_clipboard(&mut h);
        h.app.editor.set_content("keep draft");
        h.ctrl(']');
        assert_eq!(h.app.pending_attachments.len(), 1);

        let req = hub.send(HubCommand::Prompt {
            text: "queued before reset".to_string(),
        });
        let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
        assert!(ok, "queued prompt accepted before {cmd}: {err:?}");
        assert_eq!(h.app.pending().len(), 1);

        let req = hub.send(HubCommand::Prompt {
            text: cmd.to_string(),
        });
        let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
        assert!(ok, "remote {cmd} accepted: {err:?}");
        assert!(!h.app.should_quit, "{cmd} does not quit");
        assert!(h.app.pending().is_empty(), "{cmd} discards queued prompts");
        assert_eq!(h.app.editor.content().trim(), "keep draft");
        assert_eq!(h.app.pending_attachments.len(), 1);
    }
}

#[tokio::test]
async fn local_submit_cancels_pending_auto_resume_on_subagent_branch_and_queue_refusal() {
    // Queue refusal: the mailbox is full, so the human submit is refused but
    // must still cancel any pending/in-flight auto resume.
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    for i in 0..hrdr_agent::seam::MAX_INBOX_MESSAGES {
        assert_eq!(
            h.app.mailbox.send(queued_peer(&format!("peer {i}"))),
            hrdr_agent::messaging::SendStatus::Accepted
        );
    }
    h.app.pending_auto_resume = true;
    h.app.auto_resume_in_flight = true;
    let generation = h.app.auto_resume_generation;
    h.type_str("one too many");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.editor.content(), "one too many");
    assert!(
        !h.app.pending_auto_resume,
        "queue refusal must cancel pending auto_resume"
    );
    assert!(!h.app.auto_resume_in_flight);
    assert_ne!(h.app.auto_resume_generation, generation);

    // Sub-agent branch: submitting to a focused sub-agent must cancel pending
    // auto_resume before the branch returns early.
    let mut h = Harness::new(vec![]).await;
    let sub_key = h.app.registry.next_id();
    register_subagent_with_tool(&mut h.app, sub_key, "sub-call", "ok");
    h.app.registry.update(sub_key, |entry| {
        entry.running = true;
        entry.done = false;
    });
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(sub_key));
    h.app.pending_auto_resume = true;
    h.app.auto_resume_in_flight = true;
    let generation = h.app.auto_resume_generation;
    h.type_str("for the sub");
    h.press(KeyCode::Enter);
    assert!(
        !h.app.pending_auto_resume,
        "sub-agent submit must cancel pending auto_resume"
    );
    assert!(!h.app.auto_resume_in_flight);
    assert_ne!(h.app.auto_resume_generation, generation);
    assert!(
        h.app
            .registry
            .pending(sub_key)
            .iter()
            .any(|message| message.contains("for the sub")),
        "sub-agent received the prompt"
    );
}

#[tokio::test]
async fn hub_slash_busy_and_invalid_refusals_fail_ack_and_valid_slash_succeeds() {
    use hrdr_agent::hub::HubCommand;

    let mut h = Harness::new(vec![]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    let original_cwd = h.app.current_cwd();

    // Busy guards across the shared dispatcher all fail the acknowledgement.
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    for (command, needle) in [
        ("/init", "/init"),
        ("/grill-me", "/grill-me"),
        ("/resume some-session", "/resume"),
    ] {
        let req = hub.send(HubCommand::Prompt {
            text: command.to_string(),
        });
        let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
        assert!(!ok, "{command} while busy must fail its ack");
        assert!(
            err.unwrap_or_default().contains(needle),
            "{command} error names the refused command"
        );
    }
    // `/goal <text>` is the exception: never refused for being busy, it sets
    // the goal now and tells the agent with a note, queuing no command.
    let req = hub.send(HubCommand::Prompt {
        text: "/goal finish tests".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "/goal while busy succeeds: {err:?}");
    assert_eq!(
        *h.app.goal.lock().unwrap(),
        Some(hrdr_agent::Goal::new("finish tests".to_string()))
    );
    assert_eq!(h.app.queued_commands(), 0);
    h.app.registry.end_turn(hrdr_agent::MAIN_KEY);

    // Invalid arguments fail the acknowledgement without changing state.
    let req = hub.send(HubCommand::Prompt {
        text: "/cwd definitely-missing-hub-dir".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(!ok, "invalid /cwd must fail its ack");
    assert!(err.unwrap_or_default().contains("not a directory"));
    assert_eq!(h.app.current_cwd(), original_cwd);

    let temp_before = h.app.agent.lock().await.temperature();
    let req = hub.send(HubCommand::Prompt {
        text: "/temp 9".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(!ok, "invalid /temp must fail its ack");
    assert!(err.unwrap_or_default().contains("usage: /temp"));
    assert_eq!(h.app.agent.lock().await.temperature(), temp_before);

    for command in [
        "/background 999999",
        "/remote-control bogus",
        "/mode whatever",
        "/commands foo",
        "/login foo",
    ] {
        let req = hub.send(HubCommand::Prompt {
            text: command.to_string(),
        });
        let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
        assert!(!ok, "{command} must fail its ack");
        assert!(err.is_some(), "{command} reports an error");
    }
    assert!(
        h.app.command_selector.is_none(),
        "/commands foo must not open the command selector"
    );
    assert!(
        h.app.login_modal.is_none(),
        "/login foo must not open the login wizard"
    );

    // A valid slash command still succeeds.
    let req = hub.send(HubCommand::Prompt {
        text: "/status".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "valid /status succeeds: {err:?}");
}

#[tokio::test]
async fn hub_prompt_remote_control_off_acks_before_disconnecting() {
    use hrdr_agent::hub::HubCommand;
    use std::time::Duration;

    let mut h = Harness::new(vec![]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    assert!(h.app.hub_client.is_some());

    let req = hub.send(HubCommand::Prompt {
        text: "/remote-control off".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(
        ok,
        "/remote-control off acked success before disconnect: {err:?}"
    );

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if h.app.hub_client.is_none() {
                break;
            }
            let msg = h.rx.recv().await.expect("turn channel open");
            h.app.on_turn_msg(msg);
        }
    })
    .await
    .expect("hub disconnected after acknowledgment");
    assert!(h.app.hub_client.is_none());
}

#[tokio::test]
async fn hub_remote_control_off_disconnects_after_failing_followup_command() {
    use hrdr_agent::hub::HubCommand;
    use std::time::Duration;

    let mut h = Harness::new(vec![]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    let off_id = hub.send(HubCommand::Prompt {
        text: "/remote-control off".to_string(),
    });
    let temp_id = hub.send(HubCommand::Prompt {
        text: "/temp 9".to_string(),
    });

    // Process both hub commands before feeding any deferred HubDisconnect, so
    // the failing `/temp 9` runs while `/remote-control off` is in flight.
    let mut processed = 0;
    let mut stored_disconnect = None;
    while processed < 2 {
        let msg = tokio::time::timeout(Duration::from_secs(5), h.rx.recv())
            .await
            .expect("hub commands arrive")
            .expect("turn channel open");
        match msg {
            TurnMsg::HubCommand(_) => {
                h.app.on_turn_msg(msg);
                processed += 1;
            }
            TurnMsg::HubDisconnect(generation) => stored_disconnect = Some(generation),
            other => h.app.on_turn_msg(other),
        }
    }

    let mut off_ok = None;
    let mut temp_ok = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while off_ok.is_none() || temp_ok.is_none() {
            let (id, ok, _error) = hub.ack_rx.recv().await.expect("hub ack channel open");
            if id == off_id {
                off_ok = Some(ok);
            } else if id == temp_id {
                temp_ok = Some(ok);
            }
        }
    })
    .await
    .expect("both acknowledgements arrive");
    assert_eq!(off_ok, Some(true), "/remote-control off acked ok");
    assert_eq!(temp_ok, Some(false), "failing /temp 9 acked false");

    if stored_disconnect.is_none() {
        let generation = loop {
            let msg = tokio::time::timeout(Duration::from_secs(5), h.rx.recv())
                .await
                .expect("HubDisconnect arrives")
                .expect("turn channel open");
            if let TurnMsg::HubDisconnect(generation) = msg {
                break generation;
            }
            h.app.on_turn_msg(msg);
        };
        stored_disconnect = Some(generation);
    }
    h.app.on_turn_msg(TurnMsg::HubDisconnect(
        stored_disconnect.expect("disconnect scheduled"),
    ));
    assert!(
        h.app.hub_client.is_none(),
        "hub still disconnects after the failing follow-up command"
    );
}

#[tokio::test]
async fn stale_hub_disconnect_does_not_disconnect_a_reconnected_hub() {
    use hrdr_agent::hub::HubCommand;
    use std::time::Duration;

    let mut h = Harness::new(vec![]).await;
    let mut hub1 = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub1).await;

    let off_id = hub1.send(HubCommand::Prompt {
        text: "/remote-control off".to_string(),
    });
    let msg = tokio::time::timeout(Duration::from_secs(5), h.rx.recv())
        .await
        .expect("off command arrives")
        .expect("turn channel open");
    assert!(
        matches!(msg, TurnMsg::HubCommand(_)),
        "expected the off command"
    );
    h.app.on_turn_msg(msg);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (id, ok, _error) = hub1.ack_rx.recv().await.expect("ack channel open");
            if id == off_id {
                assert!(ok, "off acked ok");
                break;
            }
        }
    })
    .await
    .expect("off acknowledgement arrives");
    let stale_disconnect = loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), h.rx.recv())
            .await
            .expect("HubDisconnect arrives")
            .expect("turn channel open");
        if matches!(msg, TurnMsg::HubDisconnect(_)) {
            break msg;
        }
        h.app.on_turn_msg(msg);
    };

    // Local disconnect and reconnect before the stale deferred message lands.
    h.submit("/remote-control off").await;
    assert!(h.app.hub_client.is_none());
    let mut hub2 = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub2).await;
    assert!(h.app.hub_client.is_some());

    h.app.on_turn_msg(stale_disconnect);
    assert!(
        h.app.hub_client.is_some(),
        "stale HubDisconnect must not disconnect the new hub connection"
    );

    // The new connection still serves commands.
    let req = hub2.send(HubCommand::Prompt {
        text: "/status".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub2, &req).await;
    assert!(ok, "reconnected hub still works: {err:?}");
}

#[tokio::test]
async fn hub_resume_busy_reports_error_without_arming_local_fork_offer() {
    use hrdr_agent::hub::HubCommand;
    use std::path::PathBuf;

    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let cwd = h.app.current_cwd();
    let st = hrdr_app::SessionState {
        name: "Other".into(),
        cwd: cwd.clone(),
        model: "local://test-model".parse().unwrap(),
        messages: vec![hrdr_agent::Message::user("hello there")],
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&st, true).unwrap().unwrap();
    let busy_id = outcome.id.clone();
    let _other = outcome.open_lock.expect("first save takes the open-lock");

    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    h.app.pending_fork = Some(("local-offer".to_string(), PathBuf::from("/local-offer")));

    let req = hub.send(HubCommand::Prompt {
        text: format!("/resume {busy_id}"),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(!ok, "busy hub /resume must fail its ack");
    assert!(err.unwrap_or_default().contains("another hrdr window"));
    assert_eq!(
        h.app.pending_fork,
        Some(("local-offer".to_string(), PathBuf::from("/local-offer"))),
        "hub refused resume leaves local fork offer untouched"
    );
    assert!(h.app.state().id.is_none());
}

#[tokio::test]
async fn hub_cancel_discards_output_of_finished_undelivered_user_command() {
    use hrdr_agent::hub::{HubCommand, HubEvent};

    let mut h = Harness::new(vec![]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    h.app.user_shell = Some(super::UserShell {
        bg_id: 42,
        command: "echo done".to_string(),
    });
    *h.app.background_tasks.lock().unwrap() = vec![hrdr_tools::BackgroundTask {
        id: 42,
        label: "echo done".to_string(),
        done: true,
        result: Some("done".to_string()),
        delivered: false,
        ..Default::default()
    }];

    let req = hub.send(HubCommand::Cancel);
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "cancel accepted: {err:?}");
    let notice = wait_hub_event(&mut hub, |event| {
        matches!(
            event,
            HubEvent::Notice { message }
                if message.contains("discarded !command output from a finished command")
        )
    })
    .await;
    let HubEvent::Notice { message } = notice.event else {
        unreachable!();
    };
    assert!(
        message.contains("discarded !command output from a finished command"),
        "{message}"
    );
    assert!(h.app.user_shell.is_none());
}

#[tokio::test]
async fn hub_hidden_turn_autosave_publishes_real_session_identity_and_turn_end() {
    use hrdr_agent::hub::{HubEvent, HubRunState};

    let mut h = Harness::new(vec![MockReply::Text("hidden done".to_string())]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    assert!(
        h.app.state().id.is_none(),
        "fresh session has no durable id"
    );

    let provisional_id = super::messaging::provisional_session_id();
    h.app.launch_hidden("hidden init prompt".to_string());
    // Wait for the provisional TurnStart upload while the turn is still open;
    // once Done autosaves, the session switch prunes provisional events, so
    // this is what makes the old-epoch observation deterministic.
    let start = wait_hub_event(&mut hub, |ev| matches!(ev, HubEvent::TurnStart)).await;
    assert_eq!(
        start.session_id, provisional_id,
        "launch publishes on the provisional session id"
    );
    let old_epoch = start.producer_epoch.clone();

    h.wait_for("hidden turn done", |msg| matches!(msg, TurnMsg::Done(_)))
        .await;
    h.save_drain().await;

    let real_id = h
        .app
        .state()
        .id
        .clone()
        .expect("autosave minted the real session id");
    let expected_name = h.app.build_hub_registration().session_name;
    assert_ne!(real_id, provisional_id);

    let mut uploads = Vec::new();
    loop {
        let upload = tokio::time::timeout(std::time::Duration::from_secs(10), hub.event_rx.recv())
            .await
            .expect("hub uploads within timeout")
            .expect("hub event channel open");
        let done = matches!(upload.event, HubEvent::TurnEnd { .. });
        uploads.push(upload);
        if done {
            break;
        }
    }
    let new: Vec<_> = uploads
        .iter()
        .filter(|upload| upload.session_id == real_id)
        .collect();
    assert!(
        !new.is_empty(),
        "post-autosave events use the real session id: {uploads:?}"
    );
    let new_epoch = new[0].producer_epoch.clone();
    assert_ne!(new_epoch, old_epoch, "new session id resets the epoch");
    assert!(
        new.iter().all(|upload| upload.producer_epoch == new_epoch),
        "new-id uploads share one producer epoch"
    );
    let seqs: Vec<u64> = new.iter().map(|upload| upload.seq).collect();
    assert_eq!(
        seqs,
        (1..=new.len() as u64).collect::<Vec<_>>(),
        "the new epoch's sequence starts at 1"
    );
    assert!(matches!(
        new[0].event,
        HubEvent::StatusUpdate {
            run_state: HubRunState::Idle,
            ..
        }
    ));
    let turn_end = uploads.last().expect("turn end upload");
    assert_eq!(turn_end.session_id, real_id);
    assert_eq!(turn_end.event, HubEvent::TurnEnd { error: None });
    assert_eq!(turn_end.seq, new.len() as u64);

    let reg = hub.wait_registration(|reg| reg.session_id == real_id).await;
    assert_eq!(reg.session_id, real_id);
    assert_eq!(reg.session_name, expected_name);
    assert_eq!(reg.run_state, HubRunState::Idle);
    let state_name = h.app.state().name.clone();
    if !state_name.trim().is_empty() {
        assert_eq!(reg.session_name, state_name);
    }
    assert_eq!(hub.latest_registration(), Some(reg));
}

#[tokio::test]
async fn hub_local_cancel_publishes_idle_status_and_turn_end() {
    use hrdr_agent::hub::{HubEvent, HubRunState};
    use std::time::Duration;

    let mut h = Harness::new(vec![MockReply::ToolCall {
        name: "slow_marker".to_string(),
        args: "{}".to_string(),
    }])
    .await;
    let marker = h._tmp.path().join("hub-local-cancel-marker");
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowMarkerTool {
                marker,
                delay: Duration::from_secs(30),
            }))
    );
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    let before = hub.registration_count();
    h.type_str("start slow");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_marker").await;
    assert!(h.app.running());
    hub.wait_registration_count(before + 1).await;
    let running = hub.latest_registration().expect("running registration");
    assert_eq!(running.run_state, HubRunState::Running);
    let _ = wait_hub_event(&mut hub, |ev| matches!(ev, HubEvent::TurnStart)).await;

    // Local Ctrl+C cancels the active turn.
    h.ctrl('c');
    assert!(!h.app.running(), "local cancel stops the turn");
    assert!(h.app.turn_handle.is_none());

    let mut after_cancel = Vec::new();
    loop {
        let upload = tokio::time::timeout(Duration::from_secs(10), hub.event_rx.recv())
            .await
            .expect("cancel events within timeout")
            .expect("hub event channel open");
        let done = matches!(upload.event, HubEvent::TurnEnd { .. });
        after_cancel.push(upload);
        if done {
            break;
        }
    }
    assert!(
        after_cancel.iter().any(|upload| matches!(
            upload.event,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Idle,
                ..
            }
        )),
        "cancel publishes an Idle StatusUpdate: {after_cancel:?}"
    );
    let end = after_cancel.last().expect("turn end upload");
    assert_eq!(end.event, HubEvent::TurnEnd { error: None });
    let reg = hub
        .wait_registration(|reg| {
            reg.session_id == end.session_id && reg.run_state == HubRunState::Idle
        })
        .await;
    assert_eq!(reg.run_state, HubRunState::Idle);
}

#[tokio::test]
async fn hub_metadata_changes_publish_registration_and_status_update_without_duplicates() {
    use hrdr_agent::hub::{HubEvent, HubRunState};

    let mut h = Harness::new(vec![]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    // /rename updates the registration name and emits a StatusUpdate.
    let before = hub.registration_count();
    h.submit("/rename Demo Renamed").await;
    let reg = hub
        .wait_registration(|reg| reg.session_name == "Demo Renamed")
        .await;
    assert_eq!(reg.session_name, "Demo Renamed");
    assert_eq!(hub.registration_count(), before + 1);
    let status = wait_hub_event(&mut hub, |ev| {
        matches!(
            ev,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Idle,
                ..
            }
        )
    })
    .await;
    assert_eq!(status.session_id, reg.session_id);

    // A no-op sync must not send a duplicate Register or StatusUpdate.
    let count = hub.registration_count();
    h.app.sync_hub_registration();
    assert_eq!(
        hub.registration_count(),
        count,
        "unchanged registration must not be re-sent"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), hub.event_rx.recv())
            .await
            .is_err(),
        "unchanged sync must not emit a StatusUpdate"
    );

    // Model update through TuiHost::set_model_ref.
    {
        use hrdr_app::CommandHost;
        let mut host = super::commands::TuiHost {
            app: &mut h.app,
            from_hub: false,
            hub_error: None,
        };
        host.set_model_ref("local://other-model".parse().unwrap());
    }
    let reg = hub
        .wait_registration(|reg| reg.model == "other-model")
        .await;
    assert_eq!(reg.model, "other-model");
    assert_eq!(reg.provider, "local");
    let _ = wait_hub_event(&mut hub, |ev| {
        matches!(
            ev,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Idle,
                ..
            }
        )
    })
    .await;

    // Provider update through TuiHost::set_model_ref.
    {
        use hrdr_app::CommandHost;
        let mut host = super::commands::TuiHost {
            app: &mut h.app,
            from_hub: false,
            hub_error: None,
        };
        host.set_model_ref("zen://kimi-k2".parse().unwrap());
    }
    let reg = hub
        .wait_registration(|reg| reg.provider == "zen" && reg.model == "kimi-k2")
        .await;
    assert_eq!(reg.provider, "zen");
    assert_eq!(reg.model, "kimi-k2");
    let _ = wait_hub_event(&mut hub, |ev| {
        matches!(
            ev,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Idle,
                ..
            }
        )
    })
    .await;

    // /cwd updates the registration cwd and cwd-derived name.
    let new = tempfile::tempdir().unwrap();
    let new_path = hrdr_tools::canonical_cwd(new.path()).unwrap();
    hrdr_agent::trust::trust(&new_path, true).expect("record the trust answer");
    h.submit(&format!("/cwd {}", new_path.display())).await;
    let expected_cwd = new_path.display().to_string();
    let reg = hub.wait_registration(|reg| reg.cwd == expected_cwd).await;
    assert_eq!(reg.cwd, expected_cwd);
    let _ = wait_hub_event(&mut hub, |ev| {
        matches!(
            ev,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Idle,
                ..
            }
        )
    })
    .await;
}

#[tokio::test]
async fn hub_clear_new_and_resume_publish_provisional_and_adopted_identity() {
    use hrdr_agent::hub::HubRunState;

    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("hello reply".to_string())]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    h.type_str("hello");
    h.press(KeyCode::Enter);
    h.wait_for("turn done", |msg| matches!(msg, TurnMsg::Done(_)))
        .await;
    h.save_drain().await;
    let saved_id = h.app.state().id.clone().expect("turn minted session id");
    let reg = hub
        .wait_registration(|reg| reg.session_id == saved_id && reg.run_state == HubRunState::Idle)
        .await;
    assert_eq!(reg.run_state, HubRunState::Idle);
    let dir_name = h
        .app
        .dir_cwd
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .expect("cwd basename");

    // /clear resets to the provisional id and cwd-derived name.
    let before = hub.registration_count();
    h.submit("/clear").await;
    let provisional = super::messaging::provisional_session_id();
    hub.wait_registration_count(before + 1).await;
    let reg = hub.latest_registration().expect("clear registration");
    assert_eq!(reg.session_id, provisional);
    assert_eq!(reg.session_name, dir_name);

    // /new <name> names the provisional session.
    let before = hub.registration_count();
    h.submit("/new Named Session").await;
    hub.wait_registration_count(before + 1).await;
    let reg = hub.latest_registration().expect("new registration");
    assert_eq!(reg.session_id, provisional);
    assert_eq!(reg.session_name, "Named Session");

    // /resume adopts the saved session's id and name.
    let cwd = h.app.current_cwd();
    let st = hrdr_app::SessionState {
        name: "Resumed Session".into(),
        cwd,
        model: "local://test-model".parse().unwrap(),
        messages: vec![hrdr_agent::Message::user("resumed hello")],
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&st, true).unwrap().unwrap();
    let resumed_id = outcome.id.clone();
    drop(outcome.open_lock);
    h.submit(&format!("/resume {resumed_id}")).await;
    assert_eq!(h.app.state().id.as_deref(), Some(resumed_id.as_str()));
    let reg = hub
        .wait_registration(|reg| reg.session_id == resumed_id)
        .await;
    assert_eq!(reg.session_id, resumed_id);
    assert_eq!(reg.session_name, "Resumed Session");
}

#[tokio::test]
async fn hub_compaction_publishes_running_then_idle_registration() {
    use hrdr_agent::hub::{HubEvent, HubRunState};

    let mut h = Harness::new(vec![
        MockReply::Text("first reply".to_string()),
        MockReply::Text("compaction summary".to_string()),
    ])
    .await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    h.type_str("hello");
    h.press(KeyCode::Enter);
    h.wait_for("turn done", |msg| matches!(msg, TurnMsg::Done(_)))
        .await;
    h.save_drain().await;
    let _ = wait_hub_event(&mut hub, |ev| matches!(ev, HubEvent::TurnEnd { .. })).await;

    let before = hub.registration_count();
    h.app.spawn_compaction(None);
    hub.wait_registration_count(before + 1).await;
    let running = hub
        .latest_registration()
        .expect("compaction running registration");
    assert_eq!(running.run_state, HubRunState::Running);
    let _ = wait_hub_event(&mut hub, |ev| {
        matches!(
            ev,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Running,
                ..
            }
        )
    })
    .await;

    let before_idle = hub.registration_count();
    h.wait_for("compaction completion", |msg| {
        matches!(msg, TurnMsg::Compacted(..))
    })
    .await;
    hub.wait_registration_count(before_idle + 1).await;
    let idle = hub
        .latest_registration()
        .expect("compaction idle registration");
    assert_eq!(idle.run_state, HubRunState::Idle);
    let _ = wait_hub_event(&mut hub, |ev| {
        matches!(
            ev,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Idle,
                ..
            }
        )
    })
    .await;
}

/// A hub Cancel during a turn with a `/compact` queued drops the `/compact`
/// and names it in the cancel summary.
#[tokio::test]
async fn hub_cancel_names_a_dropped_queued_compact() {
    use hrdr_agent::hub::{HubCommand, HubEvent};
    use std::time::Duration;

    let mut h = Harness::new(vec![MockReply::ToolCall {
        name: "slow_marker".to_string(),
        args: "{}".to_string(),
    }])
    .await;
    let marker = h._tmp.path().join("hub-cancel-compact-marker");
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowMarkerTool {
                marker,
                delay: Duration::from_secs(30),
            }))
    );
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    h.type_str("start slow");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_marker").await;
    h.type_str("/compact");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.queued_commands(), 1);

    let req = hub.send(HubCommand::Cancel);
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "remote cancel acked: {err:?}");
    assert_eq!(h.app.queued_commands(), 0, "the /compact was dropped");
    let notice = wait_hub_event(&mut hub, |event| {
        matches!(event, HubEvent::Notice { message } if message.contains("cancelled active model turn"))
    })
    .await;
    let HubEvent::Notice { message } = notice.event else {
        unreachable!();
    };
    assert!(
        message.contains("dropped 1 queued command(s)"),
        "the notice names the dropped /compact: {message}"
    );
}

#[tokio::test]
async fn hub_cancelling_compaction_syncs_idle_without_unmatched_turn_end() {
    use hrdr_agent::hub::{HubEvent, HubRunState};
    use std::time::Duration;

    let mut h = Harness::new(vec![MockReply::Text("summary".to_string())]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;

    // Hold the agent lock so the compaction task stays pending while we cancel.
    let _lock = h.app.agent.clone().lock_owned().await;
    let before = hub.registration_count();
    h.app.spawn_compaction(None);
    hub.wait_registration_count(before + 1).await;
    let running = hub
        .latest_registration()
        .expect("compaction running registration");
    assert_eq!(running.run_state, HubRunState::Running);
    let _ = wait_hub_event(&mut hub, |ev| {
        matches!(
            ev,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Running,
                ..
            }
        )
    })
    .await;

    let before_idle = hub.registration_count();
    h.ctrl('c');
    assert!(
        h.app.turn_handle.is_none(),
        "cancelled compaction handle cleared"
    );
    assert!(!h.app.running());
    hub.wait_registration_count(before_idle + 1).await;
    let idle = hub
        .latest_registration()
        .expect("compaction cancel idle registration");
    assert_eq!(idle.run_state, HubRunState::Idle);
    let _ = wait_hub_event(&mut hub, |ev| {
        matches!(
            ev,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Idle,
                ..
            }
        )
    })
    .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(200), hub.event_rx.recv())
            .await
            .is_err(),
        "cancelling compaction must not emit an unmatched TurnEnd"
    );
    drop(_lock);
}

#[tokio::test]
async fn hub_quit_and_clear_settle_pending_turn_handle_without_running_flag() {
    use hrdr_agent::hub::HubEvent;

    // Local quit (restore_queued=true).
    let mut h = Harness::new(vec![]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    h.app.turn_handle = Some(tokio::spawn(async {}));
    assert!(!h.app.running(), "registry reports no running turn");
    h.app.request_quit_with(true);
    assert!(h.app.should_quit);
    assert!(h.app.turn_handle.is_none());
    let end = wait_hub_event(&mut hub, |ev| matches!(ev, HubEvent::TurnEnd { .. })).await;
    assert_eq!(end.event, HubEvent::TurnEnd { error: None });

    // Local clear (restore_queued=true).
    let mut h = Harness::new(vec![]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    h.app.turn_handle = Some(tokio::spawn(async {}));
    assert!(!h.app.running(), "registry reports no running turn");
    h.app.clear_all();
    assert!(h.app.turn_handle.is_none());
    let end = wait_hub_event(&mut hub, |ev| matches!(ev, HubEvent::TurnEnd { .. })).await;
    assert_eq!(end.event, HubEvent::TurnEnd { error: None });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hub_resume_to_different_cwd_syncs_new_cwd_without_stale_registration() {
    use hrdr_agent::hub::{HubEvent, HubRunState};

    let mut h = Harness::new(vec![]).await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    let new_dir = tempfile::tempdir().unwrap();
    let new_cwd = hrdr_tools::canonical_cwd(new_dir.path()).unwrap();
    let old_cwd = h.app.dir_cwd.display().to_string();
    assert_ne!(old_cwd, new_cwd.display().to_string());
    hrdr_agent::trust::trust(&new_cwd, true).expect("record the trust answer");

    let saved = hrdr_app::SessionState {
        name: "Other Cwd".into(),
        cwd: new_cwd.display().to_string(),
        model: "local://test-model".parse().unwrap(),
        messages: vec![hrdr_agent::Message::user("elsewhere")],
        ..Default::default()
    };
    let before = hub.registration_count();
    h.app
        .apply_session("other-cwd".to_string(), hrdr_app::Session::new(saved));
    assert_eq!(h.app.state().id.as_deref(), Some("other-cwd"));
    hub.wait_registration_count(before + 1).await;
    let expected_cwd = new_cwd.display().to_string();
    let reg = hub
        .wait_registration(|reg| reg.session_id == "other-cwd" && reg.cwd == expected_cwd)
        .await;
    assert_eq!(reg.cwd, expected_cwd);
    {
        let history = hub.registrations_rx.borrow();
        for entry in &history[before..] {
            assert_eq!(entry.session_id, "other-cwd");
            assert_eq!(
                entry.cwd, expected_cwd,
                "resume must not publish an intermediate registration with the old cwd"
            );
        }
    }
    let _ = wait_hub_event(&mut hub, |ev| {
        matches!(
            ev,
            HubEvent::StatusUpdate {
                run_state: HubRunState::Idle,
                ..
            }
        )
    })
    .await;
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), hub.event_rx.recv())
            .await
            .is_err(),
        "resume must publish one status/registration, not an old-cwd intermediate"
    );
}

#[tokio::test]
async fn request_quit_without_restore_drains_idle_queue_and_preserves_composer() {
    let mut h = Harness::new(vec![]).await;
    install_png_clipboard(&mut h);
    h.app.editor.set_content("keep draft");
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1);

    let status = h.app.registry.enqueue(
        hrdr_agent::MAIN_KEY,
        hrdr_agent::Envelope::user(hrdr_agent::Steer::plain("queued while idle")),
    );
    assert_eq!(status, hrdr_agent::messaging::SendStatus::Accepted);
    assert_eq!(h.app.pending().len(), 1);

    h.app.request_quit_with(false);
    assert!(h.app.should_quit);
    assert!(h.app.pending().is_empty(), "idle queue drained");
    assert_eq!(h.app.editor.content().trim(), "keep draft");
    assert_eq!(h.app.pending_attachments.len(), 1);
}

/// Watched-file changes during a turn emit concise notice lines (`changed`,
/// `created`, `deleted`) plus unified diffs attributed to the in-flight tool or
/// to the turn, skip `WALK_SKIP_DIRS`, dedupe native `edit`/`write`/`replace`
/// changes, and coalesce rapid bursts via debounce.
#[tokio::test]
async fn watched_file_changes_emit_notices_and_diffs_in_transcript_and_dedupe_native_edits() {
    let mut h = Harness::new(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    let tracked = root.join("src/app.rs");
    std::fs::create_dir_all(tracked.parent().unwrap()).unwrap();
    std::fs::write(&tracked, "fn main() {\n    println!(\"old\");\n}\n").unwrap();

    let doomed = root.join("obsolete.txt");
    std::fs::write(&doomed, "remove me\n").unwrap();

    let skipped = root.join("target/debug/out.txt");
    std::fs::create_dir_all(skipped.parent().unwrap()).unwrap();
    std::fs::write(&skipped, "build artifact\n").unwrap();

    // Point the app at the temp workspace and start a turn baseline.
    h.app.apply_cwd_view(root);
    h.app.file_watch.begin_turn();

    // 1. Native `edit` change is deduped — no duplicate watcher notice or diff.
    h.app.apply_event(hrdr_agent::AgentEvent::ToolStart {
        id: "edit-1".to_string(),
        name: "edit".to_string(),
        args: r#"{"path":"src/app.rs"}"#.to_string(),
    });
    std::fs::write(&tracked, "fn main() {\n    println!(\"native\");\n}\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    h.app.apply_event(hrdr_agent::AgentEvent::ToolEnd {
        id: "edit-1".to_string(),
        name: "edit".to_string(),
        result: "Replaced 1 occurrence(s) in src/app.rs\n--- a/src/app.rs\n+++ b/src/app.rs\n"
            .to_string(),
        ok: true,
    });
    // Delayed watcher event after native edit is also deduped.
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    assert!(!h.app.flush_due_file_watch(
        std::time::Instant::now() + hrdr_app::WATCH_DEBOUNCE + std::time::Duration::from_millis(10),
    ));

    // 2. Created + deleted + binary files outside any active tool call (turn-attributed).
    // Before the `shell` call below: a write seen just after a call ends is put
    // down to that call.
    let created = root.join("added.txt");
    std::fs::write(&created, "one\ntwo\n").unwrap();
    std::fs::remove_file(&doomed).unwrap();
    let binary = root.join("blob.bin");
    std::fs::write(&binary, [0u8, 1, 2, 3]).unwrap();

    h.app.on_turn_msg(TurnMsg::FileWatchEvents(vec![
        created.clone(),
        doomed.clone(),
        binary.clone(),
    ]));
    assert!(h.app.file_watch_deadline().is_some());
    assert!(h.app.flush_due_file_watch(
        std::time::Instant::now() + hrdr_app::WATCH_DEBOUNCE + std::time::Duration::from_millis(10),
    ));

    // 3. Subsequent `shell` edit to the same file + skipped `target/` write.
    h.app.apply_event(hrdr_agent::AgentEvent::ToolStart {
        id: "sh-1".to_string(),
        name: "shell".to_string(),
        args: r#"{"command":"sed -i 's/native/shell/' src/app.rs"}"#.to_string(),
    });
    std::fs::write(&tracked, "fn main() {\n    println!(\"shell\");\n}\n").unwrap();
    std::fs::write(&skipped, "updated build artifact\n").unwrap();
    h.app.on_turn_msg(TurnMsg::FileWatchEvents(vec![
        tracked.clone(),
        skipped.clone(),
    ]));
    // Index is invalidated when FileWatchEvents arrives.
    assert!(h.app.file_index_dirty);
    h.app.apply_event(hrdr_agent::AgentEvent::ToolEnd {
        id: "sh-1".to_string(),
        name: "shell".to_string(),
        result: "exit 0".to_string(),
        ok: true,
    });

    let transcript = h.app.panes.main().transcript();
    let systems: Vec<&str> = transcript
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::System(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    let diffs: Vec<&str> = transcript
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::Diff(d) => Some(d.as_str()),
            _ => None,
        })
        .collect();

    assert!(
        systems.contains(&"[shell] changed src/app.rs (+1 −1)"),
        "expected shell change notice, got: {systems:?}"
    );
    assert!(
        systems.contains(&"[turn] created added.txt (2 lines)"),
        "expected created notice, got: {systems:?}"
    );
    assert!(
        systems.contains(&"[turn] deleted obsolete.txt"),
        "expected deleted notice, got: {systems:?}"
    );
    assert!(
        systems.contains(&"[turn] created blob.bin (binary)"),
        "expected binary notice-only, got: {systems:?}"
    );
    assert!(
        !systems.iter().any(|s| s.contains("target/debug/out.txt")),
        "WALK_SKIP_DIRS path must not appear: {systems:?}"
    );
    assert!(
        diffs
            .iter()
            .any(|d| d.contains("-    println!(\"native\");")
                && d.contains("+    println!(\"shell\");")),
        "expected unified diff against post-edit baseline, got: {diffs:?}"
    );
    assert!(
        !diffs.iter().any(|d| d.contains("blob.bin")),
        "binary file must not emit a diff: {diffs:?}"
    );
}

/// Every watched-file notice in `transcript`, in order.
fn watched_notices(transcript: &[Entry]) -> Vec<&str> {
    transcript
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::System(s) => Some(s.as_str()),
            _ => None,
        })
        .collect()
}

/// A watched-file test workspace with one tracked file, the app pointed at it
/// and a main turn's baseline taken.
fn watched_workspace(h: &mut Harness) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let tracked = dir.path().join("notes.txt");
    std::fs::write(&tracked, "one\n").unwrap();
    h.app.apply_cwd_view(dir.path());
    h.app.file_watch.begin_turn();
    (dir, tracked)
}

/// The instant a watched change made now has finished its debounce.
fn after_debounce() -> std::time::Instant {
    std::time::Instant::now() + hrdr_app::WATCH_DEBOUNCE + std::time::Duration::from_millis(10)
}

/// A sub-agent's file changes belong to its own pane. Its native `edit` is
/// already shown by its own tool block, so the watcher says nothing about it
/// anywhere — even when the debounce comes due before any frame has synced the
/// panes; a change its `shell` made is noticed in its pane. The main pane,
/// whose turn is running, hears about neither.
#[tokio::test]
async fn a_subagent_edit_shows_in_its_own_pane_and_not_in_mains() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    let sub_key = 7;
    h.app
        .registry
        .register(subagent_entry(sub_key, "parent-task".to_string(), true));
    h.app.sync_panes();

    // Native edit, recorded on the sub-agent's entry the way its run records
    // it, with no pane sync between the write and the debounce flush.
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolStart {
            id: "call-1".to_string(),
            name: "edit".to_string(),
            args: r#"{"path":"notes.txt"}"#.to_string(),
        },
    );
    std::fs::write(&tracked, "two\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    assert!(
        !h.app.flush_due_file_watch(after_debounce()),
        "an in-flight sub-agent edit is not flushed"
    );
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolEnd {
            id: "call-1".to_string(),
            name: "edit".to_string(),
            result: "--- a/notes.txt\n+++ b/notes.txt\n".to_string(),
            ok: true,
        },
    );
    h.app.sync_panes();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    assert!(!h.app.flush_due_file_watch(after_debounce()));

    // A shell write, flushed by the debounce while the call is still running.
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolStart {
            id: "call-2".to_string(),
            name: "shell".to_string(),
            args: r#"{"command":"echo three > notes.txt"}"#.to_string(),
        },
    );
    std::fs::write(&tracked, "three\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    assert!(h.app.flush_due_file_watch(after_debounce()));

    let sub = h.app.panes.pane_for(sub_key).unwrap().transcript();
    assert_eq!(
        watched_notices(sub),
        vec!["[shell] changed notes.txt (+1 −1)"],
        "only the shell write is noticed, in the sub-agent's pane"
    );
    assert!(
        sub.iter()
            .any(|e| matches!(&e.kind, EntryKind::Diff(d) if d.contains("+three"))),
        "the shell write's diff is in the sub-agent's pane"
    );
    let main = h.app.panes.main().transcript();
    assert!(
        !main
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::System(_) | EntryKind::Diff(_))),
        "the main pane shows none of the sub-agent's changes: {:?}",
        watched_notices(main)
    );
    drop(dir);
}

/// A sub-agent edit the panes have not caught up with when the main agent's
/// turn ends is still known as the sub-agent's before the turn's last flush,
/// so it does not land in the main pane.
#[tokio::test]
async fn a_subagent_edit_not_yet_synced_at_turn_end_stays_out_of_main() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    let sub_key = 7;
    h.app
        .registry
        .register(subagent_entry(sub_key, "parent-task".to_string(), true));
    h.app.sync_panes();
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolStart {
            id: "call-1".to_string(),
            name: "edit".to_string(),
            args: r#"{"path":"notes.txt"}"#.to_string(),
        },
    );
    std::fs::write(&tracked, "two\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));

    h.app.end_watched_turn();
    assert!(watched_notices(h.app.panes.main().transcript()).is_empty());
    drop(dir);
}

/// A sub-agent's `shell` write whose watcher event arrives only after the call
/// has ended — the end reaches the panes first — is still the sub-agent's, even
/// while the main agent's own `task` call is running around it.
#[tokio::test]
async fn a_subagent_write_seen_after_its_call_ended_still_shows_in_its_pane() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    h.app.apply_event(hrdr_agent::AgentEvent::ToolStart {
        id: "parent-task".to_string(),
        name: "task".to_string(),
        args: "{}".to_string(),
    });
    let sub_key = 7;
    h.app
        .registry
        .register(subagent_entry(sub_key, "parent-task".to_string(), true));
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolStart {
            id: "call-1".to_string(),
            name: "shell".to_string(),
            args: r#"{"command":"echo two > notes.txt"}"#.to_string(),
        },
    );
    h.app.sync_panes();
    std::fs::write(&tracked, "two\n").unwrap();
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolEnd {
            id: "call-1".to_string(),
            name: "shell".to_string(),
            result: "exit 0".to_string(),
            ok: true,
        },
    );
    h.app.sync_panes();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    assert!(h.app.flush_due_file_watch(after_debounce()));

    assert_eq!(
        watched_notices(h.app.panes.pane_for(sub_key).unwrap().transcript()),
        vec!["[shell] changed notes.txt (+1 −1)"]
    );
    assert!(watched_notices(h.app.panes.main().transcript()).is_empty());
    drop(dir);
}

/// When the main agent's turn ends while a sub-agent's multi-file `replace` is
/// still running, the changes the watcher holds are not thrown away: they are
/// shown once the `replace` ends, less the files it reports it changed. A
/// change made after the turn ended is not among them.
#[tokio::test]
async fn changes_held_by_a_subagent_replace_at_turn_end_show_once_it_ends() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    let replaced = dir.path().join("replaced.txt");
    std::fs::write(&replaced, "old\n").unwrap();
    h.app.file_watch.begin_turn();
    let sub_key = 7;
    h.app
        .registry
        .register(subagent_entry(sub_key, "parent-task".to_string(), true));
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolStart {
            id: "call-1".to_string(),
            name: "replace".to_string(),
            args: r#"{"pattern":"old","replace":"new"}"#.to_string(),
        },
    );
    h.app.sync_panes();
    std::fs::write(&tracked, "two\n").unwrap();
    std::fs::write(&replaced, "new\n").unwrap();
    h.app.on_turn_msg(TurnMsg::FileWatchEvents(vec![
        tracked.clone(),
        replaced.clone(),
    ]));

    h.app.end_watched_turn();
    assert!(
        watched_notices(h.app.panes.main().transcript()).is_empty(),
        "nothing can be told apart from the running `replace` yet"
    );
    // Made after the main agent's turn ended: between turns, so not watched.
    let late = dir.path().join("late.txt");
    std::fs::write(&late, "late\n").unwrap();
    h.app.on_turn_msg(TurnMsg::FileWatchEvents(vec![late]));

    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolEnd {
            id: "call-1".to_string(),
            name: "replace".to_string(),
            result: "--- a/replaced.txt\n+++ b/replaced.txt\n".to_string(),
            ok: true,
        },
    );
    h.app.sync_panes();
    assert_eq!(
        watched_notices(h.app.panes.main().transcript()),
        vec!["[turn] changed notes.txt (+1 −1)"]
    );
    assert!(watched_notices(h.app.panes.pane_for(sub_key).unwrap().transcript()).is_empty());
    drop(dir);
}

/// A sub-agent `shell` call that starts and ends while the main agent's own
/// `shell` call is writing does not claim main's write: it was seen before the
/// sub-agent's call started.
#[tokio::test]
async fn a_subagent_call_ending_does_not_claim_a_main_write() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    let sub_key = 7;
    h.app
        .registry
        .register(subagent_entry(sub_key, "parent-task".to_string(), true));
    h.app.sync_panes();

    h.app.apply_event(hrdr_agent::AgentEvent::ToolStart {
        id: "main-call".to_string(),
        name: "shell".to_string(),
        args: r#"{"command":"echo two > notes.txt"}"#.to_string(),
    });
    std::fs::write(&tracked, "two\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    for ev in [
        hrdr_agent::AgentEvent::ToolStart {
            id: "sub-call".to_string(),
            name: "shell".to_string(),
            args: r#"{"command":"true"}"#.to_string(),
        },
        hrdr_agent::AgentEvent::ToolEnd {
            id: "sub-call".to_string(),
            name: "shell".to_string(),
            result: "exit 0".to_string(),
            ok: true,
        },
    ] {
        h.app.registry.record(sub_key, &ev);
        h.app.sync_panes();
    }
    h.app.apply_event(hrdr_agent::AgentEvent::ToolEnd {
        id: "main-call".to_string(),
        name: "shell".to_string(),
        result: "exit 0".to_string(),
        ok: true,
    });

    assert_eq!(
        watched_notices(h.app.panes.main().transcript()),
        vec!["[shell] changed notes.txt (+1 −1)"]
    );
    assert!(watched_notices(h.app.panes.pane_for(sub_key).unwrap().transcript()).is_empty());
    drop(dir);
}

/// An editor save seen before a sub-agent's `shell` call started is not put
/// down to that call, though it is still running when the save is flushed.
#[tokio::test]
async fn an_editor_save_before_a_subagent_call_started_stays_in_main() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    let sub_key = 7;
    h.app
        .registry
        .register(subagent_entry(sub_key, "parent-task".to_string(), true));
    h.app.sync_panes();

    std::fs::write(&tracked, "two\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolStart {
            id: "sub-call".to_string(),
            name: "shell".to_string(),
            args: r#"{"command":"sleep 5"}"#.to_string(),
        },
    );
    h.app.sync_panes();
    assert!(h.app.flush_due_file_watch(after_debounce()));

    assert_eq!(
        watched_notices(h.app.panes.main().transcript()),
        vec!["[turn] changed notes.txt (+1 −1)"]
    );
    assert!(watched_notices(h.app.panes.pane_for(sub_key).unwrap().transcript()).is_empty());
    drop(dir);
}

/// Of two sub-agents' running `shell` calls, a change is put down to the one
/// that started last, even when the panes saw it first.
#[tokio::test]
async fn a_change_goes_to_the_call_that_started_last_not_the_one_seen_last() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    // Registered first, so its pane is synced first.
    let later = 7;
    let earlier = 8;
    for key in [later, earlier] {
        h.app
            .registry
            .register(subagent_entry(key, format!("parent-{key}"), true));
    }
    h.app.sync_panes();
    for key in [earlier, later] {
        h.app.registry.record(
            key,
            &hrdr_agent::AgentEvent::ToolStart {
                id: "call-1".to_string(),
                name: "shell".to_string(),
                args: r#"{"command":"sleep 5"}"#.to_string(),
            },
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    h.app.sync_panes();
    std::fs::write(&tracked, "two\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    assert!(h.app.flush_due_file_watch(after_debounce()));

    assert_eq!(
        watched_notices(h.app.panes.pane_for(later).unwrap().transcript()),
        vec!["[shell] changed notes.txt (+1 −1)"]
    );
    assert!(watched_notices(h.app.panes.pane_for(earlier).unwrap().transcript()).is_empty());
    drop(dir);
}

/// Changes a closing turn still holds — a sub-agent's `replace` was running
/// when the main agent's turn ended — carry into the next turn, diffed against
/// what they were seen against, and show once the `replace` ends.
#[tokio::test]
async fn changes_held_at_turn_end_carry_into_the_next_turn() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    let sub_key = 7;
    h.app
        .registry
        .register(subagent_entry(sub_key, "parent-task".to_string(), true));
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolStart {
            id: "call-1".to_string(),
            name: "replace".to_string(),
            args: r#"{"pattern":"x","replace":"y"}"#.to_string(),
        },
    );
    h.app.sync_panes();
    std::fs::write(&tracked, "two\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    h.app.end_watched_turn();
    h.app.file_watch.begin_turn();

    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolEnd {
            id: "call-1".to_string(),
            name: "replace".to_string(),
            result: String::new(),
            ok: true,
        },
    );
    h.app.sync_panes();
    assert!(h.app.flush_due_file_watch(after_debounce()));
    assert_eq!(
        watched_notices(h.app.panes.main().transcript()),
        vec!["[turn] changed notes.txt (+1 −1)"]
    );
    drop(dir);
}

/// The main agent's own file changes still land in the main pane — also while
/// a sub-agent's `shell` call with the same call id is running beside them —
/// and ending main's call leaves the sub-agent's running.
#[tokio::test]
async fn a_main_agent_edit_still_shows_in_main_beside_a_running_subagent() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    let sub_key = 7;
    h.app
        .registry
        .register(subagent_entry(sub_key, "parent-task".to_string(), true));
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolStart {
            id: "call-1".to_string(),
            name: "shell".to_string(),
            args: r#"{"command":"sleep 5"}"#.to_string(),
        },
    );
    h.app.sync_panes();

    h.app.apply_event(hrdr_agent::AgentEvent::ToolStart {
        id: "call-1".to_string(),
        name: "shell".to_string(),
        args: r#"{"command":"echo two > notes.txt"}"#.to_string(),
    });
    std::fs::write(&tracked, "two\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    h.app.apply_event(hrdr_agent::AgentEvent::ToolEnd {
        id: "call-1".to_string(),
        name: "shell".to_string(),
        result: "exit 0".to_string(),
        ok: true,
    });

    assert_eq!(
        watched_notices(h.app.panes.main().transcript()),
        vec!["[shell] changed notes.txt (+1 −1)"]
    );
    assert!(
        watched_notices(h.app.panes.pane_for(sub_key).unwrap().transcript()).is_empty(),
        "the main agent's change is not the sub-agent's"
    );

    // Main's `call-1` ended, not the sub-agent's call of the same id: once the
    // ended call's window has passed, a write is put down to the sub-agent's
    // `call-1`, which is still running.
    std::thread::sleep(hrdr_app::WATCH_DEBOUNCE + std::time::Duration::from_millis(50));
    std::fs::write(&tracked, "three\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    assert!(h.app.flush_due_file_watch(after_debounce()));
    assert_eq!(
        watched_notices(h.app.panes.pane_for(sub_key).unwrap().transcript()),
        vec!["[shell] changed notes.txt (+1 −1)"]
    );
    assert_eq!(watched_notices(h.app.panes.main().transcript()).len(), 1);
    drop(dir);
}

/// A change no agent's tool call made — the user's editor — is still noticed
/// in the main pane, attributed to the turn, with a sub-agent present that has
/// made calls but is idle.
#[tokio::test]
async fn an_external_change_still_shows_in_main_with_a_subagent_present() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    let sub_key = 7;
    register_subagent_with_tool(&mut h.app, sub_key, "sub-call", "ok");
    // Past the window in which its ended call could claim a change.
    std::thread::sleep(hrdr_app::WATCH_DEBOUNCE + std::time::Duration::from_millis(50));

    std::fs::write(&tracked, "two\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    assert!(h.app.flush_due_file_watch(after_debounce()));

    assert_eq!(
        watched_notices(h.app.panes.main().transcript()),
        vec!["[turn] changed notes.txt (+1 −1)"]
    );
    assert!(watched_notices(h.app.panes.pane_for(sub_key).unwrap().transcript()).is_empty());
    drop(dir);
}

/// A sub-agent that stopped with a `replace` still open — a cancelled run never
/// ends its calls — stops holding back every watched change once its pane is no
/// longer running.
#[tokio::test]
async fn a_subagent_that_stopped_mid_replace_no_longer_holds_back_changes() {
    let mut h = Harness::new(vec![]).await;
    let (dir, tracked) = watched_workspace(&mut h);
    let sub_key = 7;
    h.app
        .registry
        .register(subagent_entry(sub_key, "parent-task".to_string(), true));
    h.app.registry.record(
        sub_key,
        &hrdr_agent::AgentEvent::ToolStart {
            id: "call-1".to_string(),
            name: "replace".to_string(),
            args: r#"{"pattern":"one","replace":"two"}"#.to_string(),
        },
    );
    h.app.sync_panes();
    std::fs::write(&tracked, "two\n").unwrap();
    h.app
        .on_turn_msg(TurnMsg::FileWatchEvents(vec![tracked.clone()]));
    assert!(
        !h.app.flush_due_file_watch(after_debounce()),
        "an open `replace` may touch any file, so nothing flushes while it runs"
    );

    h.app.registry.update(sub_key, |e| {
        e.running = false;
        e.done = true;
    });
    h.app.sync_panes();
    assert!(h.app.flush_due_file_watch(after_debounce()));
    assert_eq!(
        watched_notices(h.app.panes.main().transcript()),
        vec!["[turn] changed notes.txt (+1 −1)"]
    );
    drop(dir);
}

/// The TUI end of the hub path: a tool call in a turn is uploaded as its start,
/// its streamed output and its end, in the order the turn ran them.
#[tokio::test]
async fn a_tool_call_in_a_turn_is_uploaded_to_the_hub_as_start_output_and_end() {
    use hrdr_agent::hub::HubEvent;

    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "shell".to_string(),
            args: r#"{"command":"echo hi"}"#.to_string(),
        },
        MockReply::Text("done".to_string()),
    ])
    .await;
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    h.submit("run it").await;

    let mut uploaded = Vec::new();
    loop {
        let upload = tokio::time::timeout(std::time::Duration::from_secs(10), hub.event_rx.recv())
            .await
            .expect("hub uploads within timeout")
            .expect("hub event channel open");
        let done = matches!(upload.event, HubEvent::TurnEnd { .. });
        uploaded.push(upload.event);
        if done {
            break;
        }
    }
    let transcript: Vec<String> = uploaded
        .iter()
        .filter_map(|event| match event {
            HubEvent::TurnStart => Some("turn_start".to_string()),
            HubEvent::ToolStart { id, name, args } => {
                assert!(args.contains("echo hi"), "the call's arguments: {args}");
                Some(format!("tool_start {id} {name}"))
            }
            HubEvent::ToolOutput { id, chunk } => {
                assert!(chunk.contains("hi"), "the call's output: {chunk:?}");
                Some(format!("tool_output {id}"))
            }
            HubEvent::ToolEnd { id, name, ok, .. } => Some(format!("tool_end {id} {name} {ok}")),
            HubEvent::TextDelta { text } => Some(format!("text {text}")),
            HubEvent::TurnEnd { error } => Some(format!("turn_end {error:?}")),
            _ => None,
        })
        .collect();
    assert_eq!(
        transcript,
        [
            "turn_start",
            "tool_start call_0 shell",
            "tool_output call_0",
            "tool_end call_0 shell true",
            "text done",
            "turn_end None",
        ]
    );
}
