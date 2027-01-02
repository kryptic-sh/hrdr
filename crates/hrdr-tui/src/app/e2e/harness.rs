//! The test harness: an `App` driven against the mock server without the
//! crossterm event loop, and the helpers several areas share.

use super::*;
use crate::app::statusline::TEST_TIMEOUT;

/// Stand-in for the binary's `art.txt` (the TUI takes the art from its caller).
pub(super) const TEST_LOGO: &str = "██   ██ ██████  ██████  ██████\n██   ██ ██   ██ ██   ██ ██   ██\n███████ ██████  ██   ██ ██████\n██   ██ ██   ██ ██   ██ ██   ██\n██   ██ ██   ██ ██████  ██   ██";

/// Bound on waiting for a model switch to settle or report its completion.
const SWITCH_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Drives an [`App`] against a [`MockServer`] without the crossterm event loop.
pub(super) struct Harness {
    pub(super) app: App,
    pub(super) rx: mpsc::Receiver<TurnMsg>,
    pub(super) _mock: MockServer,
    pub(super) _tmp: tempfile::TempDir,
    /// Holds the shared data-home lock; must stay last, so the app is dropped
    /// before the lock is released.
    pub(super) _env: SharedDataHomeGuard,
}

impl Harness {
    pub(super) const DEFAULT_WIDTH: u16 = 90;
    const DEFAULT_HEIGHT: u16 = 30;

    pub(super) async fn new(replies: Vec<MockReply>) -> Self {
        Self::with_max_steps(replies, 50).await
    }

    pub(super) async fn with_max_steps(replies: Vec<MockReply>, max_steps: usize) -> Self {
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
    pub(super) async fn read_only_sandbox() -> Self {
        Self::build(vec![], 50, hrdr_tools::SandboxMode::Read, true).await
    }

    /// A session opened the way a **declined** directory opens: jailed. The
    /// effective sandbox mode is `jail` for every agent, so no `read_only` is
    /// needed; pass `true` only for a test that wants a read-only profile too.
    pub(super) async fn jailed(replies: Vec<MockReply>) -> Self {
        Self::build(replies, 50, hrdr_tools::SandboxMode::Jail, false).await
    }

    pub(super) async fn build(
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
    pub(super) async fn build_with(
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
    pub(super) async fn build_with_ui(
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
        //
        // It still holds the data-home lock shared (`_env` below) for its lifetime.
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
        let env = shared_data_home();
        let mut app = App::new(config, ui, TEST_LOGO).unwrap();
        app.status_line.set_timeout(TEST_TIMEOUT);
        let rx = app.rx.take().expect("fresh app has its receiver");
        Self {
            app,
            rx,
            _mock: mock,
            _tmp: tmp,
            _env: env,
        }
    }

    /// Build an [`App`] from the real config file and environment, as the TUI
    /// does at startup, instead of from a hand-built config. `config_text`
    /// receives the mock server's base URL and returns `config.toml`.
    pub(super) async fn build_from_loaded_config(
        replies: Vec<MockReply>,
        config_text: impl FnOnce(&str) -> String,
        configure: impl FnOnce(&mut AgentConfig),
    ) -> Self {
        let mock = MockServer::start(replies).await;
        let tmp = tempfile::tempdir().unwrap();
        let path = hrdr_agent::config_file_path().expect("config path");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, config_text(&mock.base_url)).unwrap();
        let (mut config, _diags) = AgentConfig::load_diagnosed();
        config.cwd = tmp.path().to_path_buf();
        config.max_steps = 50;
        config.context_window = Some(1000);
        configure(&mut config);
        let ui = hrdr_app::UiConfig {
            auto_resume: false,
            glyph_mode: Some("unicode".to_string()),
            color: Some("always".to_string()),
            ..Default::default()
        };
        let env = shared_data_home();
        let mut app = App::new(config, ui, TEST_LOGO).unwrap();
        app.status_line.set_timeout(TEST_TIMEOUT);
        let rx = app.rx.take().expect("fresh app has its receiver");
        Self {
            app,
            rx,
            _mock: mock,
            _tmp: tmp,
            _env: env,
        }
    }

    /// A harness on which the hosted `zen` provider is [`offline_zen`]: a test whose
    /// resume switches onto `zen://` probes nothing on the network.
    pub(super) async fn with_offline_zen(replies: Vec<MockReply>) -> Self {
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
    pub(super) async fn native() -> Self {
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

    pub(super) fn press(&mut self, code: KeyCode) {
        self.app.on_key(KeyEvent::new(code, KeyModifiers::empty()));
    }

    pub(super) fn ctrl(&mut self, c: char) {
        self.app
            .on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }

    /// Ctrl+Enter, dispatched the way the event loop dispatches it: the key asks
    /// for a flush and the driver performs it (it has to await the reaped turn).
    pub(super) async fn ctrl_enter(&mut self) {
        let action = self
            .app
            .on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
        assert!(
            matches!(action, Action::Flush),
            "Ctrl+Enter is the flush chord"
        );
        self.app.interrupt_and_flush().await;
    }

    /// A session with each editor, ready to be typed into: what is typed means the
    /// same in both.
    pub(super) async fn in_both_editors() -> [Self; 2] {
        let plain = Self::new(vec![]).await;
        let mut vim = Self::new(vec![]).await;
        vim.vim_insert();
        [plain, vim]
    }

    /// Swap in the vim editor, in Insert mode, where text is typed.
    pub(super) fn vim_insert(&mut self) {
        self.app.editor = Box::new(hrdr_editor::VimEngine::with_clipboard(test_clipboard()));
        self.press(KeyCode::Char('i'));
        assert!(self.app.editor.is_insert());
    }

    /// Send the input. Enter does in the plain editor; in vim's Insert mode it is
    /// a newline, so Esc comes first.
    pub(super) fn send_typed(&mut self) {
        if self.app.editor.mode_label() == "INSERT" {
            self.press(KeyCode::Esc);
        }
        self.press(KeyCode::Enter);
    }

    /// Whether a turn message reports a tool call starting or ending.
    fn is_tool_event(msg: &TurnMsg) -> bool {
        fn event_is_tool(event: &hrdr_agent::AgentEvent) -> bool {
            matches!(
                event,
                hrdr_agent::AgentEvent::ToolStart { .. } | hrdr_agent::AgentEvent::ToolEnd { .. }
            )
        }
        match msg {
            TurnMsg::Event(ev) => event_is_tool(ev.event()),
            TurnMsg::Session(_, ev) => match &ev.body {
                hrdr_agent::SessionEventBody::Record { record, .. } => matches!(
                    &record.body,
                    hrdr_transcript::EventBody::ToolStart { .. }
                        | hrdr_transcript::EventBody::ToolEnd { .. }
                ),
                _ => false,
            },
            _ => false,
        }
    }

    /// Whether a turn message reports a tool call starting.
    pub(super) fn is_tool_start_event(msg: &TurnMsg) -> bool {
        match msg {
            TurnMsg::Event(ev) => matches!(ev.event(), hrdr_agent::AgentEvent::ToolStart { .. }),
            TurnMsg::Session(_, ev) => matches!(
                &ev.body,
                hrdr_agent::SessionEventBody::Record { record, .. }
                    if matches!(&record.body, hrdr_transcript::EventBody::ToolStart { .. })
            ),
            _ => false,
        }
    }

    /// Whether a turn message reports a tool call starting or ending.
    pub(super) fn is_tool_round_event(msg: &TurnMsg) -> bool {
        Self::is_tool_event(msg)
    }

    pub(super) fn type_str(&mut self, s: &str) {
        for c in s.chars() {
            self.press(KeyCode::Char(c));
        }
    }

    /// Type `msg`, press Enter, then pump agent events until the turn settles.
    pub(super) async fn submit(&mut self, msg: &str) {
        self.type_str(msg);
        self.press(KeyCode::Enter);
        self.pump().await;
    }

    /// Drain turn messages until an `ask` modal is open and backed by a live
    /// queued request. Bounded so a missing ask fails the test instead of
    /// hanging. Never use `pump` while an ask is open: the tool keeps the turn
    /// running until answered or cancelled.
    pub(super) async fn await_ask(&mut self) {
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

    /// The request body that carried `needle`, waiting for it to reach the
    /// model.
    ///
    /// A queued question's answer is delivered to the asking agent as a user
    /// message, so it lands in the request of the turn that message starts or
    /// steers — never in the one that asked the question.
    ///
    /// Pumps on every round, whether or not a turn is running: an agent that
    /// has already marked itself idle can still have its `Done` waiting in the
    /// channel, and applying it is what starts the turn for input queued behind
    /// the one that ended.
    pub(super) async fn await_body(&mut self, needle: &str) -> String {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(body) = self
                ._mock
                .bodies()
                .into_iter()
                .find(|body| body.contains(needle))
            {
                return body;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no request carried {needle:?}: {:?}",
                self._mock.bodies()
            );
            self.pump().await;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// Pump agent events until the transcript shows `name`'s call open (started,
    /// not done) — the point at which its tool task exists, so whatever the test
    /// does next is what decides that task's fate.
    pub(super) async fn await_tool_start(&mut self, name: &str) {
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

    /// Handle the end of the main agent's turn, for a test that began one without
    /// running it.
    pub(super) fn finish_turn(&mut self) {
        self.app.on_turn_msg(TurnMsg::Done(hrdr_agent::TurnOutcome {
            generation: self.app.registry.turn_generation(hrdr_agent::MAIN_KEY),
            ..Default::default()
        }));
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
    pub(super) async fn settle_switch(&mut self) {
        let wait = async {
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
        };
        tokio::time::timeout(SWITCH_WAIT, wait)
            .await
            .expect("timed out waiting for the switch to complete or report an error");
    }

    /// Hand the app one agent event as a running turn would.
    ///
    /// A turn records the event on the agent's own entry and then wakes the
    /// frontend ([`hrdr_agent::AgentRegistry::start_turn`]) — the transcript, the
    /// counters and the turn clock all come from that record, for every agent. A
    /// test that fabricates an event without a turn behind it has to do both, or it
    /// is exercising a path that does not exist.
    pub(super) fn inject(&mut self, ev: hrdr_agent::AgentEvent) {
        let ev = self.app.registry.record(hrdr_agent::MAIN_KEY, ev);
        self.app.on_turn_msg(TurnMsg::Event(ev));
    }

    /// Drain turn messages through the next `SwitchComplete`, applying each as
    /// it goes, and return its completion. One helper for tests that assert on
    /// the completion a switch posted rather than only on the state it left.
    pub(super) async fn await_switch_completion(&mut self) -> hrdr_app::SwitchCompletion {
        let wait = async {
            loop {
                let msg = self.rx.recv().await.expect("turn channel closed");
                let completion = match &msg {
                    TurnMsg::SwitchComplete(_, _, completion) => Some(completion.clone()),
                    _ => None,
                };
                self.app.on_turn_msg(msg);
                if let Some(completion) = completion {
                    return completion;
                }
            }
        };
        tokio::time::timeout(SWITCH_WAIT, wait)
            .await
            .expect("timed out waiting for a switch completion")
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
    ///
    /// Safe to call while the agent is idle: it still drains whatever the channel
    /// holds — the unread `Done` and the relaunch it triggers included — and
    /// returns at once when nothing is waiting.
    pub(super) async fn pump(&mut self) {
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
    pub(super) async fn save_drain(&mut self) {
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
    pub(super) async fn wait_for(&mut self, what: &str, pred: impl Fn(&TurnMsg) -> bool) {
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
    pub(super) fn render(&mut self) -> String {
        self.render_h(Self::DEFAULT_HEIGHT)
    }

    /// Render the whole UI to a [`TestBackend`] of the given height — the
    /// layout probe (e.g. the todo-panel cut-off at short terminals) renders
    /// at every height rather than the fixed [`Self::DEFAULT_HEIGHT`] default.
    pub(super) fn render_h(&mut self, height: u16) -> String {
        buffer_to_string(&self.frame_h(height))
    }

    /// Render the whole UI to a [`TestBackend`] of the given width and
    /// [`Self::DEFAULT_HEIGHT`], flattened to text.
    pub(super) fn render_w(&mut self, width: u16) -> String {
        buffer_to_string(&self.frame_at(width, Self::DEFAULT_HEIGHT))
    }

    /// Render the whole UI to a [`TestBackend`] and hand back the painted
    /// buffer, for a test that asserts on styles or geometry rather than text.
    pub(super) fn frame(&mut self) -> Buffer {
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
pub(super) const OFFLINE_ENDPOINT: &str = "http://127.0.0.1:1/v1";

/// Define `zen` as a `[providers.zen]` table on [`OFFLINE_ENDPOINT`]. A switch onto
/// a `zen://` model re-derives its window, and with the built-in endpoint that
/// means a probe of opencode.ai from inside a test.
pub(super) fn offline_zen(config: &mut AgentConfig) {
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
pub(super) fn click_at(app: &mut App, column: u16, row: u16) {
    use crossterm::event::{
        MouseButton,
        MouseEvent,
        MouseEventKind,
    };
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

/// Wheel one notch at a cell: up shows earlier rows, down later ones. It is the
/// only mouse event a panel scroll answers to, so a test that scrolls a panel
/// drives this rather than the transcript's own keys.
pub(super) fn wheel_at(app: &mut App, up: bool, column: u16, row: u16) {
    use crossterm::event::{
        KeyModifiers,
        MouseEvent,
        MouseEventKind,
    };
    app.on_mouse(MouseEvent {
        kind: if up {
            MouseEventKind::ScrollUp
        } else {
            MouseEventKind::ScrollDown
        },
        column,
        row,
        modifiers: KeyModifiers::empty(),
    });
}

pub(super) fn buffer_to_string(buf: &Buffer) -> String {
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

/// A block's padding row may carry the left bar (`┃`). Strip it before asking
/// whether the row is blank.
pub(super) fn without_bar(row: &str) -> &str {
    row.trim_start_matches(crate::ui::BORDER_BAR).trim()
}

/// The user entries in the transcript, in order.
pub(super) fn user_entries(h: &Harness) -> Vec<String> {
    h.app
        .transcript()
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::User(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}

pub(super) fn queued_peer(body: &str) -> hrdr_agent::Envelope {
    hrdr_agent::Envelope::peer(hrdr_agent::PeerMessage {
        sender: hrdr_agent::PeerIdentity {
            session_id: "peer-session".into(),
            session_name: "reviewer".into(),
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

/// The screen row of the first line containing `needle`, in a `render()`-style
/// newline-joined buffer string.
pub(super) fn line_index_of(screen: &str, needle: &str) -> Option<u16> {
    screen
        .lines()
        .position(|l| l.contains(needle))
        .map(|i| i as u16)
}

/// The screen row of the first row containing `needle` in the terminal's
/// current buffer, or `None` when it is off-screen.
pub(super) fn screen_row_of(term: &Terminal<TestBackend>, needle: &str) -> Option<u16> {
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

/// A delegated agent's registry entry, spawned by the `task` call `tool_id`:
/// mid-run when `running`, otherwise finished.
///
/// It carries `bg_id` as a live delegated run does — the id its prompt routes
/// by — so a fixture the test means to be reachable gets its messages.
pub(super) fn subagent_entry(key: u64, tool_id: String, running: bool) -> hrdr_agent::AgentEntry {
    let sub = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    hrdr_agent::AgentEntry {
        key,
        bg_id: Some(key),
        tool_id: Some(tool_id),
        label: "sub".to_string(),
        profile: None,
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
        stamp: std::sync::Arc::new(hrdr_agent::StampSource::new()),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: hrdr_agent::AgentState::Loaded(hrdr_agent::AgentHandle::new(sub)),
        mailbox: hrdr_agent::Mailbox::new(),
        running,
        compacting: false,
        done: !running,
        delivered: false,
        pinned: true,
        transcript: None,
        transcript_dir: None,
        // A live delegated run always carries the stem its child transcript was
        // minted with (`delegation::worker`), which is its durable `AgentRef`.
        transcript_stem: Some(hrdr_agent::SubagentId::new(format!("{key:03}-sub"))),
        restored: None,
        retention: Default::default(),
        peer_access: false,
        residency: None,
    }
}

pub(super) fn register_subagent_with_tool(app: &mut App, key: u64, call_id: &str, result: &str) {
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

/// Whether a `!command` test must skip for want of a shell — locally only; on CI
/// a missing shell fails it.
pub(super) fn no_user_shell() -> bool {
    hrdr_test_support::skip_for_want_of(
        "a shell (bash or sh)",
        hrdr_tools::Shell::detect().is_some(),
    )
}

/// A tool that takes its time and is **not** detachable — the
/// `write`-with-a-slow-hook shape, without needing a hook.
pub(super) struct SlowMarkerTool {
    pub(super) marker: std::path::PathBuf,
    pub(super) delay: std::time::Duration,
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

/// A PNG header plus filler — the smallest byte string that sniffs as one.
pub(super) fn png_bytes(pad: usize) -> Vec<u8> {
    let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
    v.resize(v.len() + pad, 0);
    v
}

/// A clipboard backend answering only what the test programs into it.
pub(super) fn mock_clipboard(
    caps: hjkl_clipboard::Capabilities,
) -> hjkl_clipboard::backend::mock::MockBackend {
    hjkl_clipboard::backend::mock::MockBackend::new(hjkl_clipboard::BackendKind::Mock, caps)
}

/// The clipboard every test app starts with: its own empty [`mock_clipboard`],
/// so a test run never opens — or leaves content in — the machine's real one.
/// `pub(crate)` because the test-only `App` constructors in `app::startup`
/// hand it to `new_with_options`.
pub(crate) fn test_clipboard() -> Option<hjkl_clipboard::Clipboard> {
    Some(hjkl_clipboard::Clipboard::with_backend(Box::new(
        mock_clipboard(hjkl_clipboard::Capabilities::all()),
    )))
}

/// Put one running detached command into the app's registry — the state the
/// `shell` tool leaves right after `background: true`.
pub(super) fn push_background_command(h: &mut Harness, id: u64, label: &str, log: &str) {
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

pub(super) fn mouse_move(column: u16, row: u16) -> crossterm::event::MouseEvent {
    crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Moved,
        column,
        row,
        modifiers: crossterm::event::KeyModifiers::NONE,
    }
}

pub(super) fn install_png_clipboard(h: &mut Harness) {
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

/// A test app's clipboard — the field's and the vim host's — is the mock
/// `make_clipboard` builds, never the machine's real one: that one is shared
/// by every process on the machine, so a set in one test would show in any
/// other and leave the suite-runner's text behind. `make_clipboard` is what
/// builds each of them, so a plain app asks it for one clipboard and a vim app
/// for two (the engine's and the field's).
#[tokio::test]
async fn a_test_app_clipboard_is_a_mock_and_make_clipboard_builds_each_one() {
    // `make_clipboard` runs once per clipboard the app owns.
    let _env = shared_data_home();
    let tmp = tempfile::tempdir().expect("temp cwd");
    let made = std::cell::Cell::new(0);
    let build = |vim_mode: bool| {
        let config = AgentConfig {
            base_url: "http://127.0.0.1:1/v1".to_string(),
            model: "local://test-model".parse().unwrap(),
            cwd: tmp.path().to_path_buf(),
            context_window: Some(1000),
            sandbox: hrdr_tools::SandboxMode::None,
            ..Default::default()
        };
        let ui = hrdr_app::UiConfig {
            auto_resume: false,
            vim_mode,
            ..Default::default()
        };
        App::new_with_options(config, ui, TEST_LOGO, false, true, || {
            made.set(made.get() + 1);
            test_clipboard()
        })
        .expect("a test app builds")
    };
    let _plain_app = build(false);
    assert_eq!(
        made.get(),
        1,
        "a plain app's one clipboard comes from make_clipboard"
    );
    made.set(0);
    let _vim_app = build(true);
    assert_eq!(
        made.get(),
        2,
        "a vim app's two clipboards — the engine's and the field's — come from \
         make_clipboard"
    );

    // Both harness kinds start on the mock: `Clipboard::kind()` names the
    // backend an app really opened.
    let plain = Harness::new(vec![]).await;
    assert_eq!(
        plain
            .app
            .clipboard
            .as_ref()
            .expect("a test app starts with a clipboard")
            .kind(),
        hjkl_clipboard::BackendKind::Mock,
        "a plain editor's clipboard is the mock, not the machine's"
    );
    let vim = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| ui.vim_mode = true,
    )
    .await;
    assert_eq!(
        vim.app
            .clipboard
            .as_ref()
            .expect("a test app starts with a clipboard")
            .kind(),
        hjkl_clipboard::BackendKind::Mock,
        "a vim editor's clipboard is the mock, not the machine's"
    );
}

/// `await_body` must pump on every round, not only while a turn runs: on the
/// attached-host path the `Done` that starts a prompt queued behind a turn can
/// arrive after the agent already marked itself idle, so a guard on `running()`
/// skips it.
#[tokio::test]
async fn await_body_starts_a_prompt_queued_behind_an_ended_turn() {
    const QUEUED: &str = "queued behind the turn";
    let mut h = Harness::new(vec![
        // Held open so the prompt below is queued while the turn runs.
        MockReply::Delayed {
            delay: std::time::Duration::from_millis(2000),
            reply: Box::new(MockReply::Text("first reply".to_string())),
        },
        MockReply::Text("second reply".to_string()),
    ])
    .await;

    h.type_str("start");
    h.press(KeyCode::Enter);
    // Wait until the first request is in flight, so the prompt below arrives
    // after that request was built and cannot ride along in it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while h._mock.bodies().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "the first request reached the mock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(h.app.running(), "the first turn is still running");
    let generation = h.app.registry.turn_generation(hrdr_agent::MAIN_KEY);
    h.app
        .route_hub_prompt(QUEUED.to_string())
        .expect("the prompt is accepted while the turn runs");
    assert_eq!(
        h.app.registry.turn_generation(hrdr_agent::MAIN_KEY),
        generation,
        "the prompt queued behind the running turn instead of opening one"
    );

    // Let the turn end without draining the channel: the agent is idle while
    // the host's `Done` still waits to be applied, and applying it is what
    // starts the queued prompt's turn.
    while h.app.running() {
        assert!(
            std::time::Instant::now() < deadline,
            "the first turn finished"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let bodies = h._mock.bodies();
    assert!(
        bodies.len() == 1 && !bodies[0].contains(QUEUED),
        "one request went out, without the queued prompt: {}",
        bodies.len()
    );

    let body = h.await_body(QUEUED).await;
    assert!(
        body.contains(QUEUED),
        "the queued prompt reached the model: {body}"
    );
}

/// A live `Harness` holds the data-home lock shared, blocking
/// `isolated_data_home()` on another thread until it drops.
#[tokio::test]
async fn a_live_harness_blocks_isolated_data_home_until_it_drops() {
    use std::sync::mpsc::{
        self,
        RecvTimeoutError,
    };
    use std::time::Duration;

    // Only a hang guard: the waiter also waits for every sibling test holding
    // the lock.
    const RETURN_TIMEOUT: Duration = Duration::from_secs(600);

    let h = Harness::new(vec![]).await;
    THREAD_ROOT_HOLD.with(|hold| {
        let hold = hold.borrow();
        assert_eq!(
            hold.shared, 1,
            "the harness holds the data-home lock shared on this thread"
        );
        assert!(
            hold.read_guard.is_some(),
            "the harness holds the read guard on this thread"
        );
    });
    let (started_tx, started_rx) = mpsc::channel();
    let (acquired_tx, acquired_rx) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        started_tx
            .send(())
            .expect("signal before the isolated call");
        let _guard = isolated_data_home();
        let _ = acquired_tx.send(());
    });
    started_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the waiter thread started");
    match acquired_rx.recv_timeout(Duration::from_millis(250)) {
        Err(RecvTimeoutError::Timeout) => {}
        Ok(()) => panic!("isolated_data_home() returned while the Harness was alive"),
        Err(RecvTimeoutError::Disconnected) => match waiter.join() {
            Ok(()) => panic!("the waiter thread ended without reporting"),
            Err(payload) => std::panic::resume_unwind(payload),
        },
    }
    drop(h);
    THREAD_ROOT_HOLD.with(|hold| {
        let hold = hold.borrow();
        assert_eq!(
            hold.shared, 0,
            "the harness released its shared hold on drop"
        );
        assert!(
            hold.read_guard.is_none(),
            "the harness released its read guard on drop"
        );
    });
    match acquired_rx.recv_timeout(RETURN_TIMEOUT) {
        Ok(()) => waiter.join().expect("the waiter thread finishes"),
        Err(RecvTimeoutError::Timeout) => {
            panic!("isolated_data_home() did not return after the Harness dropped")
        }
        Err(RecvTimeoutError::Disconnected) => match waiter.join() {
            Ok(()) => panic!("the waiter thread ended without reporting"),
            Err(payload) => std::panic::resume_unwind(payload),
        },
    }
}
