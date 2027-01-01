//! The TUI, started for real, in a real terminal, on every OS we ship to.
//!
//! Everything else that tests the interface drives `App` against ratatui's
//! `TestBackend`: no terminal, no process, no OS. That proves the widgets lay out.
//! It cannot prove the *program* runs — raw mode, the alternate screen, the
//! keyboard-enhancement flags, the panic hook, the terminal restore on exit. Those
//! live in `hrdr_tui::run`, they differ per platform (ConPTY is not a pty), and
//! until now nothing exercised them: CI's "smoke" job ran `--version` and `--help`,
//! which never construct a terminal at all. A build could start, paint garbage or
//! panic on the first frame, and ship green.
//!
//! So: allocate a pty (a ConPTY on Windows), spawn the built binary in it, wait for
//! the session header to actually appear on the screen, type `quit`, and require a
//! clean exit. It is the smallest test that would have caught "the Windows build
//! doesn't start".
//!
//! The agent never talks to anything: the config defines a provider on a closed
//! port, so the health probe fails and the TUI carries on — which is itself worth
//! knowing. (The endpoint belongs to the provider; there is no flag that could point
//! hrdr at a dead address, so the test writes the provider it wants into an isolated
//! config.toml.)

// This is its own test binary: it does NOT get the library's `#[cfg(test)]` code, so it
// links the sandbox ctor itself. Without this line the test would run against the
// developer's real `$HOME`. Every `tests/*.rs` in the workspace carries it, and
// `every_test_binary_is_sandboxed` fails the build for one that does not.
extern crate hrdr_test_support;

mod common;

use common::{
    skip_for_want_of_a_pty,
    visible,
};
use std::io::{
    Read,
    Write,
};
use std::sync::{
    Arc,
    Mutex,
};
use std::time::{
    Duration,
    Instant,
};

use portable_pty::{
    CommandBuilder,
    PtySize,
    native_pty_system,
};

/// How long to wait for the first frame. Generous: a cold CI runner is slow, and
/// a flaky timeout in this test is worse than a slow one.
const BOOT: Duration = Duration::from_secs(60);
/// How long to wait for the process to leave after being told to quit.
const EXIT: Duration = Duration::from_secs(30);
/// Grace for output still in flight. A ConPTY hands its buffer over when it is torn
/// down, so a child that has already exited can still have a screenful coming.
const DRAIN: Duration = Duration::from_secs(2);

/// The pty's write end, shared by the handshake responder and the keystrokes.
type Writer = Arc<Mutex<Box<dyn Write + Send>>>;

fn grab_writer(w: &Writer) -> std::sync::MutexGuard<'_, Box<dyn Write + Send>> {
    w.lock().unwrap_or_else(|e| e.into_inner())
}

/// Lock the screen, ignoring poisoning. A test that panics mid-assertion should
/// report *its* failure, not have the reader thread die of a poisoned mutex and
/// report that instead.
fn grab(screen: &Arc<Mutex<String>>) -> std::sync::MutexGuard<'_, String> {
    screen.lock().unwrap_or_else(|e| e.into_inner())
}

/// What one run of the TUI in a pty did.
struct Run {
    /// Everything it painted, with the escape codes stripped.
    screen: String,
    status: portable_pty::ExitStatus,
    /// It quit on its own, before being told to. A TUI that exits by itself the
    /// moment it is put in a terminal is broken, however cleanly it exits — so this
    /// is a fact the tests assert on, not one the harness papers over.
    exited_unbidden: bool,
}

/// Run the TUI in a pty: wait for it to paint, type `keys`, and see it out.
///
/// Panics on pty allocation failure — call [`skip_for_want_of_a_pty`] first,
/// which skips outside CI when a Landlock sandbox inherited from the parent
/// hrdr process blocks `/dev/ptmx`.
fn run_tui(keys: &str) -> Run {
    let home = tempfile::tempdir().expect("temp home");
    let project = tempfile::tempdir().expect("temp project");
    let runtime = tempfile::tempdir().expect("temp runtime");

    // THE ENDPOINT BELONGS TO THE PROVIDER — so a deliberately-unreachable endpoint
    // is a provider defined at one. `XDG_CONFIG_HOME` is this tempdir (below), so
    // this is the config the child reads, and the developer's own is never touched.
    let config_dir = home.path().join("hrdr");
    std::fs::create_dir_all(&config_dir).expect("temp config dir");
    std::fs::write(
        config_dir.join("config.toml"),
        "model = \"dead://pty-smoke\"\n\n[providers.dead]\nbase_url = \"http://127.0.0.1:1/v1\"\n",
    )
    .expect("write config.toml");

    let pty = native_pty_system()
        .openpty(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open pty");

    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_hrdr"));
    // The identity + endpoint come from the config above (`dead://pty-smoke` at a
    // closed port): the health probe fails, and the TUI must come up anyway.
    cmd.args(["--no-auto-resume", "--no-bell"]);
    cmd.cwd(project.path());
    common::isolate_pty_child(&mut cmd, home.path(), Some(runtime.path()));
    // The TUI is what a user sees AFTER they have answered for this directory,
    // so answer it here, in the throwaway trust store the isolation points at.
    // Without this the child stops on the trust question and every assertion
    // below reads a prompt instead of a first frame.
    pre_trust(home.path(), project.path());

    let mut child = pty.slave.spawn_command(cmd).expect("spawn hrdr");
    // The child holds the only slave handle it needs; ours would keep the pty open
    // and the reader below would never see EOF.
    drop(pty.slave);

    let reader = pty.master.try_clone_reader().expect("pty reader");
    // Shared: the drainer answers the terminal handshake below, and the test
    // types into the same pty afterwards. Both the handshake and the
    // `WouldBlock`-is-not-EOF rule live in `common::drain_pty` — they are Windows
    // traps this file hit first, and a second copy of them would drift.
    let writer: Writer = Arc::new(Mutex::new(pty.master.take_writer().expect("pty writer")));
    let screen = common::drain_pty(reader, Arc::clone(&writer));

    // Take a copy rather than hold the lock: the assertions below panic *with* the
    // screen in their message, and panicking while holding the guard poisons the
    // mutex — which then kills the reader thread and buries the real failure under
    // a second, meaningless one.
    let snapshot = || -> String { visible(&grab(&screen)) };

    // The session header names the model it is running on. Waiting for it means the
    // terminal was set up, a frame was composed, and the frame reached the screen —
    // which is the whole question this test exists to answer.
    let start = Instant::now();
    while !snapshot().contains("pty-smoke") {
        // A ConPTY hands its output over when it is torn down, so a child that has
        // already exited may still have a screenful in flight. Drain before
        // concluding anything about what it painted — otherwise a *quick* program
        // looks like a silent one.
        if let Some(status) = child.try_wait().expect("poll child") {
            std::thread::sleep(DRAIN);
            let seen = snapshot();
            assert!(
                seen.contains("pty-smoke"),
                "hrdr exited ({status:?}) without painting. Screen ({} bytes):\n{seen}",
                seen.len()
            );
            break;
        }
        let seen = snapshot();
        assert!(
            start.elapsed() < BOOT,
            "the TUI never painted a frame in {BOOT:?} ({} bytes read). Screen so far:\n{seen}",
            seen.len()
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // Did it stay up to be typed at, or leave on its own?
    let early = child.try_wait().expect("poll child");
    let exited_unbidden = early.is_some();

    let status = match early {
        Some(status) => status,
        None => {
            {
                let mut w = grab_writer(&writer);
                w.write_all(keys.as_bytes()).expect("write keys");
                w.flush().expect("flush keys");
            }
            let start = Instant::now();
            loop {
                if let Some(status) = child.try_wait().expect("poll child") {
                    break status;
                }
                if start.elapsed() > EXIT {
                    child.kill().expect("kill child");
                    panic!(
                        "hrdr did not exit within {EXIT:?} of being told to quit. Screen:\n{}",
                        snapshot()
                    );
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    };

    std::thread::sleep(DRAIN);
    Run {
        screen: snapshot(),
        status,
        exited_unbidden,
    }
}

/// The built binary starts a real TUI in a real terminal, paints its first frame,
/// and exits cleanly when told to — on Linux, macOS and Windows.
///
/// This is the test that "build + smoke" could not be: `--version` and `--help`
/// return before a terminal is ever constructed, so every OS-specific thing the TUI
/// does on the way up — raw mode, the alternate screen, ConPTY vs pty — went
/// unexercised until a user ran it.
#[test]
fn the_tui_starts_paints_and_exits_cleanly() -> Result<(), String> {
    if skip_for_want_of_a_pty() {
        return Ok(());
    }
    let Run {
        screen,
        status,
        exited_unbidden,
    } = run_tui("quit\r");

    assert!(
        !exited_unbidden,
        "hrdr quit on its own, without being asked. A TUI that will not stay up in a \
         terminal is broken however cleanly it leaves ({status:?}). Screen:\n{screen}"
    );
    assert!(
        status.success(),
        "hrdr exited {status:?} after `quit`. Screen:\n{screen}"
    );
    // A panic inside the alternate screen is invisible unless the hook restores the
    // terminal first — the exact failure the panic hook in `hrdr_tui::run` exists to
    // prevent. If one happened, it is in this output, and the test must not pass.
    assert!(
        !screen.contains("panicked at"),
        "the TUI panicked. Screen:\n{screen}"
    );
    // The session header rendered: the model it was launched with is on screen.
    assert!(
        screen.contains("pty-smoke"),
        "the session header never showed the model. Screen:\n{screen}"
    );
    Ok(())
}

/// A closed endpoint is a warning, not a crash.
///
/// hrdr probes the endpoint on the way up (health + context window). The pty test
/// above runs on a provider defined at a closed port, so this asserts what a user
/// whose `[providers.*]` `base_url` is wrong (or whose server is not up) sees: a
/// running TUI that tells them, rather than a binary that dies on startup with a
/// connection error.
#[test]
fn an_unreachable_endpoint_does_not_take_the_tui_down() -> Result<(), String> {
    if skip_for_want_of_a_pty() {
        return Ok(());
    }
    let Run {
        screen,
        status,
        exited_unbidden,
    } = run_tui("quit\r");
    assert!(status.success(), "Screen:\n{screen}");
    assert!(
        !exited_unbidden,
        "a dead endpoint must not make the TUI quit. Screen:\n{screen}"
    );
    assert!(
        screen.contains("pty-smoke"),
        "the TUI must come up and stay up with a dead endpoint. Screen:\n{screen}"
    );
    Ok(())
}

// ─── Interactive sessions against a live mock endpoint ───────────────────────
//
// The two tests above prove the TUI *starts* against a dead endpoint. These
// drive whole interactions against the in-process mock in `common`:
//   7. a submitted prompt's streamed reply renders;
//   8. Esc cancels an in-flight turn without killing the app, which then quits
//      cleanly;
//   9. a resize while idle is survived, and a stdin EOF (every pty handle on our
//      side closed) restores the terminal and exits.
//
// They reuse the pty plumbing above (`visible`, `grab`, `grab_writer`, the boot
// constants). Tests 7 and 8 use a background reader thread (`Session`) so the
// test can type and watch the screen at once; test 9 keeps the reader in-hand so
// it can be dropped to close the pty (a blocking reader on a background thread
// can never be unblocked to release its fd, so it could not signal EOF).

use common::{
    Chat,
    MockServer,
    stop_chunk,
    text_chunk,
    tool_args_chunk,
    tool_calls_stop_chunk,
    tool_start_chunk,
};

/// Spawn `hrdr` in a fresh pty against `base_url`, with HOME/XDG/cwd isolated to
/// throwaway dirs (mirrors `run_tui`). Returns the child, the master (for resize
/// / close), a reader, a writer, and the tempdirs (kept alive by the caller).
#[allow(clippy::type_complexity)]
fn spawn_pty(
    base_url: &str,
    env: &[(&str, &str)],
) -> (
    Box<dyn portable_pty::Child + Send + Sync>,
    Box<dyn portable_pty::MasterPty + Send>,
    Box<dyn Read + Send>,
    Box<dyn Write + Send>,
    tempfile::TempDir,
    tempfile::TempDir,
    tempfile::TempDir,
) {
    let home = tempfile::tempdir().expect("temp home");
    let project = tempfile::tempdir().expect("temp project");
    let runtime = tempfile::tempdir().expect("temp runtime");
    common::write_config(home.path(), base_url);

    let pty = native_pty_system()
        .openpty(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open pty");

    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_hrdr"));
    cmd.args(["--no-auto-resume", "--no-bell"]);
    cmd.cwd(project.path());
    common::isolate_pty_child(&mut cmd, home.path(), Some(runtime.path()));
    // Answered here for the same reason as `run_tui`'s.
    pre_trust(home.path(), project.path());
    for (key, value) in env {
        cmd.env(key, value);
    }

    let child = pty.slave.spawn_command(cmd).expect("spawn hrdr");
    drop(pty.slave);
    let reader = pty.master.try_clone_reader().expect("pty reader");
    let writer = pty.master.take_writer().expect("pty writer");
    (child, pty.master, reader, writer, home, project, runtime)
}

/// Record `project` as trusted in a throwaway `$XDG_DATA_HOME`, the way the
/// user would have on their first launch. Mirrors `hrdr_agent::trust`'s format:
/// one canonical directory per line.
fn pre_trust(data_home: &std::path::Path, project: &std::path::Path) {
    let dir = data_home.join("hrdr");
    std::fs::create_dir_all(&dir).expect("data dir");
    let canonical = std::fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    std::fs::write(
        dir.join("trusted-dirs"),
        format!("{}\n", canonical.display()),
    )
    .expect("write trusted-dirs");
}

/// A live TUI in a pty with a background reader thread, kept open across steps.
struct Session {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    writer: Writer,
    screen: Arc<Mutex<String>>,
    _home: tempfile::TempDir,
    _project: tempfile::TempDir,
    _runtime: tempfile::TempDir,
}

impl Session {
    fn spawn(base_url: &str) -> Session {
        Self::spawn_with_env(base_url, &[])
    }

    /// [`Session::spawn`] with extra environment for the child.
    fn spawn_with_env(base_url: &str, env: &[(&str, &str)]) -> Session {
        let (child, master, reader, writer, home, project, runtime) = spawn_pty(base_url, env);
        let writer = Arc::new(Mutex::new(writer));
        // Answers the ConPTY cursor-position query too (see `run_tui`).
        let screen = common::drain_pty(reader, Arc::clone(&writer));
        Session {
            child,
            master,
            writer,
            screen,
            _home: home,
            _project: project,
            _runtime: runtime,
        }
    }

    fn snapshot(&self) -> String {
        visible(&grab(&self.screen))
    }

    /// Poll until `needle` is on screen, or fail with the screen attached.
    fn wait_for(&mut self, needle: &str, timeout: Duration) {
        let start = Instant::now();
        loop {
            if self.snapshot().contains(needle) {
                return;
            }
            if let Some(status) = self.child.try_wait().expect("poll child") {
                std::thread::sleep(DRAIN);
                assert!(
                    self.snapshot().contains(needle),
                    "child exited ({status:?}) before {needle:?} appeared. Screen:\n{}",
                    self.snapshot()
                );
                return;
            }
            assert!(
                start.elapsed() < timeout,
                "timed out waiting for {needle:?}. Screen:\n{}",
                self.snapshot()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn send(&self, keys: &str) {
        let mut w = grab_writer(&self.writer);
        w.write_all(keys.as_bytes()).expect("write keys");
        w.flush().expect("flush keys");
    }

    /// Resize the pty. On Unix this raises SIGWINCH in the child; the TUI must
    /// repaint at the new size without crashing.
    fn resize(&self, cols: u16, rows: u16) {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("resize pty");
    }

    fn is_alive(&mut self) -> bool {
        self.child.try_wait().expect("poll child").is_none()
    }

    /// Wait for the child to exit; kill + panic on timeout so a hang is a
    /// failure, not a stuck test.
    fn wait_exit(&mut self, timeout: Duration) -> portable_pty::ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().expect("poll child") {
                return status;
            }
            if start.elapsed() > timeout {
                let _ = self.child.kill();
                panic!(
                    "hrdr did not exit within {timeout:?}. Screen:\n{}",
                    self.snapshot()
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            if let Err(error) = self.child.kill() {
                eprintln!("could not kill PTY child during cleanup: {error}");
                return;
            }
            if let Err(error) = self.child.wait() {
                eprintln!("could not reap PTY child during cleanup: {error}");
            }
        }
    }
}

/// On Windows a paste reaches hrdr whole only under a modern console host, so
/// the paste tests need the pinned one (`scripts/pin-conpty.ps1`) beside the
/// test binary: `portable-pty` loads that `conpty.dll`, which starts that
/// `OpenConsole.exe`. Skipped locally without it, failing on CI.
fn skip_without_the_pinned_conpty_host() -> bool {
    if !cfg!(windows) {
        return false;
    }
    let exe = std::env::current_exe().expect("test binary path");
    let dir = exe.parent().expect("test binary directory");
    hrdr_test_support::skip_for_want_of(
        "the pinned ConPTY host beside the test binary (scripts/pin-conpty.ps1)",
        dir.join("conpty.dll").is_file() && dir.join("OpenConsole.exe").is_file(),
    )
}

fn bracketed_paste_stays_in_the_draft(newline: &str) {
    if skip_for_want_of_a_pty() || skip_without_the_pinned_conpty_host() {
        return;
    }
    let server = MockServer::start(vec![Chat::Sse(vec![
        text_chunk("paste", "PASTE_REPLY_COMPLETE"),
        stop_chunk("paste"),
        "[DONE]".to_string(),
    ])]);
    let mut session = Session::spawn(&server.base_url());
    session.wait_for("mock-model", BOOT);
    let payload = format!("paste café 🦀{newline}second line{newline}PASTE_INPUT_CONSUMEDΩ");
    // Separate writes exercise partial framing without relying on an OS read
    // preserving write boundaries.
    for fragment in ["\x1b[20", "0~", &payload, "\x1b[2", "01~"] {
        session.send(fragment);
        std::thread::sleep(Duration::from_millis(30));
    }
    // The final glyph follows every newline and is absent from the initial UI.
    // A single glyph also survives incremental terminal redraws splitting words.
    session.wait_for("Ω", EXIT);
    let before_enter = server.chat_bodies();
    assert!(
        before_enter.is_empty(),
        "paste submitted {} requests before explicit Enter ({newline:?})",
        before_enter.len()
    );
    session.send("\r");
    session.wait_for("PASTE_REPLY_COMPLETE", EXIT);
    session.send("\x11");
    assert!(session.wait_exit(EXIT).success());
    let bodies = server.chat_bodies();
    assert_eq!(
        bodies.len(),
        1,
        "one paste must produce one request: {bodies:#?}"
    );
    let messages = bodies[0]["messages"].as_array().expect("messages array");
    let user = messages
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .expect("user message");
    // A user turn carries a local-time stamp for the model; the pasted text
    // follows it unchanged.
    let content = user["content"].as_str().expect("text content");
    assert_eq!(
        hrdr_agent::strip_user_timestamp(content),
        payload.replace("\r\n", "\n")
    );
}

#[test]
fn bracketed_paste_lf_waits_for_explicit_enter() {
    bracketed_paste_stays_in_the_draft("\n");
}

#[test]
fn bracketed_paste_crlf_waits_for_explicit_enter() {
    bracketed_paste_stays_in_the_draft("\r\n");
}

/// Explicit child entry point: never reads the invoking terminal unless the
/// isolated PTY parent supplied the guard variable.
#[cfg(windows)]
#[test]
#[ignore = "spawned only by console_records_preserve_framed_paste"]
fn console_record_child() -> std::io::Result<()> {
    console_input_child(false)
}

#[cfg(windows)]
#[test]
#[ignore = "spawned only by console_stream_preserves_framed_paste"]
fn console_stream_child() -> std::io::Result<()> {
    console_input_child(true)
}

#[cfg(windows)]
fn console_input_child(stream: bool) -> std::io::Result<()> {
    if std::env::var_os("HRDR_PTY_EVENT_CHILD").is_none() {
        return Ok(());
    }
    use crossterm::event::{
        EnableBracketedPaste,
        EnableMouseCapture,
    };
    use crossterm_winapi::{
        Console,
        ConsoleMode,
        Handle,
        InputRecord,
    };

    // SetConsoleMode's ENABLE_VIRTUAL_TERMINAL_INPUT ABI flag.
    const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;
    struct RestoreMode(ConsoleMode, u32);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            if let Err(error) = self.0.set_mode(self.1) {
                eprintln!("restore input mode failed: {error}");
            }
        }
    }
    let mode = ConsoleMode::from(Handle::current_in_handle()?);
    let original = mode.mode()?;
    let restore = RestoreMode(mode, original);
    let mut out = std::io::stdout();
    crossterm::terminal::enable_raw_mode()?;
    crossterm::execute!(out, EnableBracketedPaste, EnableMouseCapture)?;
    let after_mouse = restore.0.mode()?;
    let requested = if std::env::var_os("HRDR_PTY_NO_VT").is_some() {
        after_mouse & !ENABLE_VIRTUAL_TERMINAL_INPUT
    } else {
        after_mouse | ENABLE_VIRTUAL_TERMINAL_INPUT
    };
    restore.0.set_mode(requested)?;
    let readback = restore.0.mode()?;
    writeln!(
        out,
        "MODE {original} {after_mouse} {requested} {readback}\r"
    )?;
    assert_eq!(readback, requested);
    writeln!(out, "EVENT_CHILD_READY\r")?;
    out.flush()?;
    if stream {
        // Blocking stdin is bounded only by the parent's timeout/kill; this is
        // a preservation experiment, not a production cancellation mechanism.
        let mut input = std::io::stdin().lock();
        let mut bytes = [0; 256];
        loop {
            let count = input.read(&mut bytes)?;
            assert_ne!(count, 0, "stdin ended before sentinel");
            for byte in &bytes[..count] {
                writeln!(out, "BYTE {byte} END\r")?;
            }
            out.flush()?;
            if bytes[..count].contains(&b'!') {
                restore.0.set_mode(original)?;
                writeln!(out, "RESTORED {}\r", restore.0.mode()?)?;
                out.flush()?;
                return Ok(());
            }
        }
    }
    let console = Console::from(Handle::current_in_handle()?);
    let deadline = Instant::now() + EXIT;
    loop {
        assert!(Instant::now() < deadline, "raw record child timed out");
        for record in console.read_console_input()? {
            if let InputRecord::KeyEvent(key) = record {
                let modifiers = (0..u32::BITS)
                    .map(|bit| 1u32 << bit)
                    .filter(|bit| key.control_key_state.has_state(*bit))
                    .fold(0, |state, bit| state | bit);
                writeln!(
                    out,
                    "RECORD {} {} {} {} {} END\r",
                    key.u_char,
                    u8::from(key.key_down),
                    key.virtual_key_code,
                    modifiers,
                    key.repeat_count
                )?;
                out.flush()?;
                // This ASCII sentinel is outside the payload, independent of
                // control-key translation and the bracketed-paste delimiters.
                if key.key_down && key.u_char == u16::from(b'!') {
                    restore.0.set_mode(original)?;
                    writeln!(out, "RESTORED {}\r", restore.0.mode()?)?;
                    out.flush()?;
                    return Ok(());
                }
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(windows)]
#[test]
fn console_records_preserve_framed_paste() {
    console_input_preserves_framed_paste(false);
}

#[cfg(windows)]
#[test]
fn console_stream_preserves_framed_paste() {
    console_input_preserves_framed_paste(true);
}

#[cfg(windows)]
fn console_input_preserves_framed_paste(stream: bool) {
    if skip_for_want_of_a_pty() || skip_without_the_pinned_conpty_host() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let pty = native_pty_system()
        .openpty(PtySize {
            rows: 40,
            cols: 200,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("event pty");
    let mut cmd = CommandBuilder::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        if stream {
            "console_stream_child"
        } else {
            "console_record_child"
        },
        "--ignored",
        "--nocapture",
    ]);
    cmd.env("HRDR_PTY_EVENT_CHILD", "1");
    cmd.env("TERM", "xterm-256color");
    cmd.cwd(project.path());
    let child = pty.slave.spawn_command(cmd).expect("spawn event child");
    drop(pty.slave);
    let writer = Arc::new(Mutex::new(pty.master.take_writer().unwrap()));
    let screen = common::drain_pty(pty.master.try_clone_reader().unwrap(), Arc::clone(&writer));
    let mut session = Session {
        child,
        master: pty.master,
        writer,
        screen,
        _home: home,
        _project: project,
        _runtime: runtime,
    };
    session.wait_for("EVENT_CHILD_READY", BOOT);
    let payload = "paste café 🦀\nLF\rCR\r\nCRLF\t\x01\x08\x7fΩ";
    let framed = format!("\x1b[200~{payload}\x1b[201~");
    session.send(&framed);
    for fragment in ["\x1b[20", "0~", payload, "\x1b[2", "01~"] {
        session.send(fragment);
        std::thread::sleep(Duration::from_millis(30));
    }
    session.send("!");
    assert!(session.wait_exit(EXIT).success());
    std::thread::sleep(DRAIN);
    let trace = session.snapshot();
    println!("{trace}");
    if stream {
        let bytes: Vec<u8> = trace
            .split("BYTE ")
            .skip(1)
            .map(|record| {
                record
                    .split(" END")
                    .next()
                    .unwrap()
                    .parse()
                    .expect("numeric byte")
            })
            .collect();
        assert_eq!(
            bytes,
            format!("{framed}{framed}!").as_bytes(),
            "stdin UTF-8 must preserve both write shapes; trace:\n{trace}"
        );
    } else {
        let units: Vec<u16> = trace
            .split("RECORD ")
            .skip(1)
            .flat_map(|record| {
                let fields: Vec<u16> = record
                    .split(" END")
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .map(|field| field.parse().expect("numeric record field"))
                    .collect();
                assert_eq!(fields.len(), 5, "malformed record: {record}");
                // Alt-code text arrives on VK_MENU release, including surrogate
                // units. Modifier-only records have no text; do not restrict text
                // to virtual-key zero or key-down records.
                const VK_MENU: u16 = 0x12;
                let carries_text =
                    fields[0] != 0 && (fields[1] == 1 || (fields[1] == 0 && fields[2] == VK_MENU));
                std::iter::repeat_n(
                    fields[0],
                    if carries_text {
                        usize::from(fields[4])
                    } else {
                        0
                    },
                )
            })
            .collect();
        let expected: Vec<u16> = format!("{framed}{framed}!").encode_utf16().collect();
        assert_eq!(
            units, expected,
            "raw UTF-16 must preserve both write shapes; trace:\n{trace}"
        );
    }
    let mode_fields: Vec<u32> = trace
        .split("MODE ")
        .nth(1)
        .expect("mode trace")
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .map(|field| field.parse().expect("numeric mode field"))
        .collect();
    assert_eq!(mode_fields.len(), 4);
    assert_eq!(mode_fields[2], mode_fields[3]);
    assert!(trace.contains(&format!("RESTORED {}", mode_fields[0])));
}

/// 7. A submitted prompt drives a turn against the mock, and the streamed reply
///    renders on screen; the app then quits cleanly.
#[test]
fn a_submitted_prompt_streams_its_reply() -> Result<(), String> {
    if skip_for_want_of_a_pty() {
        return Ok(());
    }
    let server = MockServer::start(vec![Chat::Sse(vec![
        text_chunk("c1", "STREAMED_REPLY_TOKEN"),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])]);
    let mut s = Session::spawn(&server.base_url());
    s.wait_for("mock-model", BOOT);
    // Type a prompt and submit it.
    s.send("hello there\r");
    // The mock's reply must reach the transcript.
    s.wait_for("STREAMED_REPLY_TOKEN", EXIT);
    assert!(
        !s.snapshot().contains("panicked at"),
        "the TUI panicked. Screen:\n{}",
        s.snapshot()
    );
    // And it still quits cleanly afterwards.
    s.send("quit\r");
    let status = s.wait_exit(EXIT);
    assert!(
        status.success(),
        "exit after reply. Screen:\n{}",
        s.snapshot()
    );
    Ok(())
}

/// 8. A double Esc cancels an in-flight turn (the mock holds the stream open)
///    without killing the app — the first press only arms, a `[cancelled]` note
///    appears on the second, and `quit` then exits cleanly.
#[test]
fn escape_cancels_a_turn_without_killing_the_app() -> Result<(), String> {
    if skip_for_want_of_a_pty() {
        return Ok(());
    }
    // Open the stream with a visible marker, then hold it: the turn stays
    // running until we cancel it.
    let server = MockServer::start(vec![Chat::Hang(vec![text_chunk("c1", "PARTIAL_TOKEN")])]);
    let mut s = Session::spawn(&server.base_url());
    s.wait_for("mock-model", BOOT);
    s.send("do something\r");
    // The turn is streaming (the partial chunk rendered) — it is in-flight.
    s.wait_for("PARTIAL_TOKEN", EXIT);
    // Esc arms, and the second Esc cancels.
    s.send("\x1b");
    s.wait_for("Press Esc again to interrupt", EXIT);
    s.send("\x1b");
    // The app records the cancellation and stays up.
    s.wait_for("cancelled", EXIT);
    assert!(
        s.is_alive(),
        "Esc must cancel the turn, not quit the app. Screen:\n{}",
        s.snapshot()
    );
    assert!(
        !s.snapshot().contains("panicked at"),
        "the TUI panicked. Screen:\n{}",
        s.snapshot()
    );
    // The app still quits cleanly on request.
    s.send("quit\r");
    let status = s.wait_exit(EXIT);
    assert!(
        status.success(),
        "clean exit after a cancel. Screen:\n{}",
        s.snapshot()
    );
    Ok(())
}

/// 9. A resize while idle does not crash the TUI, and a deliberate quit
///    restores the terminal and exits cleanly.
///
/// Note on "closing stdin": in a pty, stdin *is* the terminal, so dropping the
/// pty master doesn't deliver a plain stdin EOF — it hangs the terminal up
/// (SIGHUP), which the kernel turns into a signal-kill, not the clean
/// `EventStream`-ended exit the TUI's `None => break` arm handles. So the exit
/// this asserts is the one a user actually types: Ctrl+Q, the immediate quit the
/// welcome banner advertises. (It used to be Ctrl+D, back when an empty input
/// made that a shell-style EOF quit; Ctrl+D only scrolls now.)
#[test]
fn resize_is_survived_and_a_quit_exits_cleanly() -> Result<(), String> {
    if skip_for_want_of_a_pty() {
        return Ok(());
    }
    let server = MockServer::start(vec![]);
    let mut s = Session::spawn(&server.base_url());
    s.wait_for("mock-model", BOOT);

    // Resize while idle — the child gets SIGWINCH and must repaint, not crash.
    s.resize(120, 40);
    s.resize(80, 24);
    // Give the repaints a moment to land, then confirm it is still up and sane.
    std::thread::sleep(DRAIN);
    assert!(
        s.is_alive(),
        "a resize must not take the TUI down. Screen:\n{}",
        s.snapshot()
    );
    assert!(
        !s.snapshot().contains("panicked at"),
        "the TUI panicked on resize. Screen:\n{}",
        s.snapshot()
    );

    // Ctrl+Q: the immediate, deliberate quit.
    s.send("\x11");
    let status = s.wait_exit(EXIT);
    assert!(
        status.success(),
        "Ctrl+Q must exit cleanly, got {status:?}. Screen:\n{}",
        s.snapshot()
    );
    assert!(
        !s.snapshot().contains("panicked at"),
        "the TUI panicked on quit. Screen:\n{}",
        s.snapshot()
    );
    Ok(())
}

/// Whether the pty's line discipline reads by the line, as it does outside raw
/// mode.
#[cfg(unix)]
fn cooked_mode(master: &dyn portable_pty::MasterPty) -> bool {
    let termios = master.get_termios().expect("the terminal's settings");
    format!("{:?}", termios.local_flags).contains("ICANON")
}

/// Run a command in the TUI that leaves a `sleep` running, and return its pid.
#[cfg(unix)]
fn start_sleeper(s: &Session) -> u32 {
    let pid_file = s._project.path().join("started.pid");
    s.send("!sleep 120 & echo $! > started.pid; wait\r");
    let start = Instant::now();
    loop {
        if let Some(pid) = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|text| text.strip_suffix('\n')?.parse().ok())
        {
            return pid;
        }
        assert!(
            start.elapsed() < EXIT,
            "no command. Screen:\n{}",
            s.snapshot()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
fn signal(signal: &str, pid: u32) {
    let sent = std::process::Command::new("kill")
        .arg(format!("-{signal}"))
        .arg(pid.to_string())
        .status()
        .expect("run kill");
    assert!(sent.success(), "kill -{signal} {pid}");
}

#[cfg(unix)]
fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < EXIT, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A SIGTERM takes what the TUI started with it, hands the terminal back and
/// ends the process by that signal.
#[cfg(unix)]
#[test]
fn a_terminated_tui_takes_its_command_and_restores_the_terminal() -> Result<(), String> {
    if skip_for_want_of_a_pty() {
        return Ok(());
    }
    let server = MockServer::start(vec![]);
    let mut s = Session::spawn(&server.base_url());
    s.wait_for("mock-model", BOOT);
    let started = start_sleeper(&s);
    assert!(!cooked_mode(&*s.master), "the TUI is in raw mode");

    signal("TERM", s.child.process_id().expect("a running child"));

    let status = s.wait_exit(EXIT);
    assert!(
        format!("{status:?}").contains("Terminated"),
        "ended by SIGTERM: {status:?}"
    );
    wait_until("the command to end", || !hrdr_tools::process_alive(started));
    wait_until("the alternate screen to be left", || {
        grab(&s.screen).contains("\x1b[?1049l")
    });
    assert!(cooked_mode(&*s.master), "raw mode was left on");
    Ok(())
}

/// A TUI blocked in a write to a terminal nobody reads, with a command running.
#[cfg(target_os = "linux")]
struct Stalled {
    session: Session,
    command: u32,
    hrdr: u32,
}

#[cfg(target_os = "linux")]
impl Stalled {
    fn new(base_url: &str) -> Stalled {
        let (child, master, mut reader, writer, home, project, runtime) = spawn_pty(base_url, &[]);
        let writer = Arc::new(Mutex::new(writer));
        let screen = Arc::new(Mutex::new(String::new()));
        let stall = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (sink, stopped, answer) =
            (Arc::clone(&screen), Arc::clone(&stall), Arc::clone(&writer));
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                if stopped.load(std::sync::atomic::Ordering::SeqCst) {
                    // Holds the pty's read end open, unread.
                    std::thread::park();
                    continue;
                }
                let Ok(n @ 1..) = reader.read(&mut buf) else {
                    break;
                };
                if buf[..n].windows(4).any(|w| w == b"\x1b[6n") {
                    let mut w = grab_writer(&answer);
                    let _ = w.write_all(b"\x1b[1;1R");
                    let _ = w.flush();
                }
                grab(&sink).push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        });
        let mut session = Session {
            child,
            master,
            writer,
            screen,
            _home: home,
            _project: project,
            _runtime: runtime,
        };
        session.wait_for("mock-model", BOOT);
        let command = start_sleeper(&session);
        let hrdr = session.child.process_id().expect("a running child");
        stall.store(true, std::sync::atomic::Ordering::SeqCst);
        // Each new size repaints the whole screen, until the pty takes no more.
        // Where the kernel hides what a thread waits in, enough of them are sent
        // to fill any pty buffer.
        let mut resizes = 0;
        wait_until("a write to block", || {
            resizes += 1;
            session.resize(400, 100 + resizes % 2);
            std::thread::sleep(Duration::from_millis(100));
            blocked_in_a_terminal_write(hrdr).unwrap_or(resizes >= HIDDEN_STALL_RESIZES)
        });
        Stalled {
            session,
            command,
            hrdr,
        }
    }
}

/// Repaints that fill a pty whatever its buffer.
#[cfg(target_os = "linux")]
const HIDDEN_STALL_RESIZES: u16 = 50;

/// Whether a thread of `pid` sleeps in the pty's write, or `None` where the
/// kernel or the container does not say what its threads wait in.
#[cfg(target_os = "linux")]
fn blocked_in_a_terminal_write(pid: u32) -> Option<bool> {
    let tasks = std::fs::read_dir(format!("/proc/{pid}/task")).ok()?;
    let waits: Vec<String> = tasks
        .flatten()
        .filter_map(|task| std::fs::read_to_string(task.path().join("wchan")).ok())
        .filter(|wchan| wchan != "0")
        .collect();
    (!waits.is_empty()).then(|| {
        waits
            .iter()
            .any(|wchan| wchan.contains("n_tty_write") || wchan.contains("wait_woken"))
    })
}

/// A terminal that has stopped reading does not keep a signalled TUI alive.
#[cfg(target_os = "linux")]
#[test]
fn a_terminated_tui_ends_though_its_terminal_reads_nothing() -> Result<(), String> {
    if skip_for_want_of_a_pty() {
        return Ok(());
    }
    let server = MockServer::start(vec![]);
    let mut stalled = Stalled::new(&server.base_url());

    signal("TERM", stalled.hrdr);

    let status = stalled.session.wait_exit(EXIT);
    assert!(
        format!("{status:?}").contains("Terminated"),
        "ended by SIGTERM: {status:?}"
    );
    wait_until("the command to end", || {
        !hrdr_tools::process_alive(stalled.command)
    });
    assert!(
        cooked_mode(&*stalled.session.master),
        "raw mode was left on"
    );
    Ok(())
}

/// A second signal ends the process at once, while the first still waits on the
/// terminal.
#[cfg(target_os = "linux")]
#[test]
fn a_second_signal_ends_a_tui_waiting_on_its_terminal() -> Result<(), String> {
    if skip_for_want_of_a_pty() {
        return Ok(());
    }
    let server = MockServer::start(vec![]);
    let mut stalled = Stalled::new(&server.base_url());

    signal("TERM", stalled.hrdr);
    // The groups are killed before the terminal is restored.
    wait_until("the command to end", || {
        !hrdr_tools::process_alive(stalled.command)
    });
    signal("HUP", stalled.hrdr);

    let status = stalled.session.wait_exit(EXIT);
    assert!(
        format!("{status:?}").contains("Hangup"),
        "ended by the second signal: {status:?}"
    );
    Ok(())
}

/// 10. A mouse drag across the transcript selects text and copies it on release.
///
/// The app captures the mouse, so the terminal's own select-to-copy never
/// reaches it — this is the replacement, and only a real terminal proves the
/// whole chain: SGR mouse reports arriving as press/drag/release, the cells
/// being read back out of the painted frame, and the toast that reports the
/// result. `isolate_pty_child` pins OSC 52, so the copy reaches the terminal
/// and not the machine's clipboard, and the assertion waits on the success
/// toast's own words — "to clipboard", which neither failure toast ("clipboard
/// write failed", "clipboard unavailable") carries.
#[test]
fn a_mouse_drag_selects_the_transcript_and_copies_it() -> Result<(), String> {
    if skip_for_want_of_a_pty() {
        return Ok(());
    }
    let server = MockServer::start(vec![]);
    let mut s = Session::spawn(&server.base_url());
    s.wait_for("mock-model", BOOT);

    // SGR mouse reports (1-based cells): press left, drag with it held (button
    // 0 + the 32 motion bit), release. The band covers the banner and welcome
    // text at the top of the transcript, so there is something under it.
    s.send("\x1b[<0;4;4M");
    s.send("\x1b[<32;60;12M");
    s.send("\x1b[<0;60;12m");

    s.wait_for("to clipboard", EXIT);
    assert!(
        s.is_alive(),
        "a drag-copy must not take the TUI down. Screen:\n{}",
        s.snapshot()
    );
    assert!(
        !s.snapshot().contains("panicked at"),
        "the TUI panicked on a drag-copy. Screen:\n{}",
        s.snapshot()
    );

    s.send("quit\r");
    let status = s.wait_exit(EXIT);
    assert!(
        status.success(),
        "clean exit after a drag-copy. Screen:\n{}",
        s.snapshot()
    );
    Ok(())
}

/// 11. Ctrl+G hands the terminal to `$VISUAL` and takes it back: what the editor
///     wrote lands in the input box of a TUI that is still running, which then
///     quits cleanly.
///
/// Suspending and resuming is the terminal handover no other test performs, and
/// the one that broke on Windows: crossterm refuses the keyboard-enhancement pop
/// there, the refusal aborted the restore, and the `?` on it ended the session —
/// pressing Ctrl+G quit hrdr instead of opening the editor.
///
/// The "editor" is a one-line Python script that overwrites the draft file: only
/// an editor that really ran, followed by a TUI that really resumed and repainted,
/// puts its text on the screen.
#[test]
fn ctrl_g_returns_from_the_editor_to_a_live_tui() -> Result<(), String> {
    if skip_for_want_of_a_pty() {
        return Ok(());
    }
    let python = ["python3", "python"].into_iter().find(|exe| {
        std::process::Command::new(exe)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    });
    if hrdr_test_support::skip_for_want_of("a Python interpreter", python.is_some()) {
        return Ok(());
    }
    let editor = format!(
        "{} -c \"import sys; open(sys.argv[1], 'w').write('EDITED_BY_THE_EDITOR')\"",
        python.expect("checked above")
    );
    let server = MockServer::start(vec![]);
    let mut s = Session::spawn_with_env(&server.base_url(), &[("VISUAL", &editor)]);
    s.wait_for("mock-model", BOOT);

    s.send("\x07");
    s.wait_for("EDITED_BY_THE_EDITOR", EXIT);
    assert!(
        s.is_alive(),
        "returning from the editor must resume the TUI, not end it. Screen:\n{}",
        s.snapshot()
    );
    assert!(
        !s.snapshot().contains("panicked at"),
        "the TUI panicked around the editor. Screen:\n{}",
        s.snapshot()
    );

    s.send("\x11");
    let status = s.wait_exit(EXIT);
    assert!(
        status.success(),
        "clean exit after the editor. Screen:\n{}",
        s.snapshot()
    );
    Ok(())
}

/// 12. Session messaging between a live TUI and another session, across real
///     processes: the model lists the peer and messages it, the peer's reply
///     wakes the idle TUI as peer input, and quitting leaves discovery.
///
/// The peer is a messaging runtime in this test process; both use the suite's
/// private discovery directory (`HRDR_IPC_DIR`, inherited by the child).
#[test]
fn a_live_tui_messages_a_peer_and_is_woken_by_its_reply() -> Result<(), String> {
    use hrdr_agent::messaging::{
        Messaging,
        SendStatus,
    };
    use hrdr_tools::local_ipc::UserDirectory;

    if skip_for_want_of_a_pty() {
        return Ok(());
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let peer_id = format!("pty-peer-{}", std::process::id());
    let peer_mailbox = hrdr_agent::Mailbox::new();
    let peer = rt
        .block_on(Messaging::start(
            UserDirectory::open().unwrap(),
            peer_id.clone(),
            "pty peer".into(),
            "/pty-peer".into(),
            peer_mailbox.clone(),
        ))
        .unwrap();
    let tool = |id: &str, name: &str, args: &str| {
        Chat::Sse(vec![
            tool_start_chunk(id, &format!("call-{id}"), name),
            tool_args_chunk(id, args),
            tool_calls_stop_chunk(id),
            "[DONE]".to_string(),
        ])
    };
    let text = |id: &str, reply: &str| {
        Chat::Sse(vec![
            text_chunk(id, reply),
            stop_chunk(id),
            "[DONE]".to_string(),
        ])
    };
    let send_args = serde_json::json!({
        "session_id": peer_id,
        "cwd": "/pty-peer",
        "message": "PING_FROM_TUI",
    })
    .to_string();
    let server = MockServer::start(vec![
        tool("t1", "session_list", "{}"),
        tool("t2", "session_message", &send_args),
        text("t3", "SENT_TO_PEER"),
        text("t4", "PEER_REPLY_SEEN"),
    ]);
    let trace_dir = tempfile::tempdir().expect("temp wake trace dir");
    let trace_file = trace_dir.path().join("wake-trace.log");
    let trace_path = trace_file.to_string_lossy().into_owned();
    let mut s = Session::spawn_with_env(
        &server.base_url(),
        &[("HRDR_MESSAGING_TRACE_FILE", trace_path.as_str())],
    );
    s.wait_for("mock-model", BOOT);
    // The first frame is painted before messaging's background start finishes.
    // `Messaging::start` publishes the registration before returning, so
    // discovery alone says nothing about the app loop having installed the
    // runtime slot. Wait for the app loop's own `on_messaging_started ok` trace:
    // it runs synchronously on the loop task, and `set_active` completes before
    // that task can read the keypress below.
    let start = Instant::now();
    loop {
        let trace = std::fs::read_to_string(&trace_file).unwrap_or_default();
        if trace.contains("on_messaging_started err") {
            panic!(
                "the TUI's messaging runtime failed to start. Wake trace:\n{trace}\nScreen:\n{}",
                s.snapshot()
            );
        }
        if trace.contains("on_messaging_started ok") {
            break;
        }
        if let Some(status) = s.child.try_wait().expect("poll child") {
            std::thread::sleep(DRAIN);
            let trace = std::fs::read_to_string(&trace_file).unwrap_or_default();
            panic!(
                "the TUI exited ({status:?}) before its messaging runtime started. Wake trace:\n\
                 {trace}\nScreen:\n{}",
                s.snapshot()
            );
        }
        assert!(
            start.elapsed() < BOOT,
            "the TUI's messaging runtime never started within {BOOT:?}. Wake trace:\n{trace}\n\
             Screen:\n{}",
            s.snapshot()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // Also confirm this project's session is discoverable before prompting it.
    let project = s._project.path().to_path_buf();
    let canonical_project = std::fs::canonicalize(&project).unwrap_or_else(|_| project.clone());
    let place = project
        .file_name()
        .expect("project dir has a name")
        .to_string_lossy()
        .into_owned();
    let same_cwd = |cwd: &str| {
        let cwd = std::path::Path::new(cwd);
        cwd == project.as_path() || cwd == canonical_project.as_path()
    };
    let start = Instant::now();
    loop {
        let found = rt.block_on(peer.discover_detailed()).unwrap();
        if found
            .live
            .iter()
            .any(|session| same_cwd(&session.working_directory))
        {
            break;
        }
        if let Some(status) = s.child.try_wait().expect("poll child") {
            std::thread::sleep(DRAIN);
            panic!(
                "the TUI exited ({status:?}) before its session for {place:?} was published. \
                 Discovery live: {:?}; unreachable: {:?}. Screen:\n{}",
                found
                    .live
                    .iter()
                    .map(|session| (&session.session_id, &session.working_directory))
                    .collect::<Vec<_>>(),
                found.unreachable,
                s.snapshot()
            );
        }
        assert!(
            start.elapsed() < BOOT,
            "the TUI session for {place:?} ({project:?}) was never published within {BOOT:?}. \
             Discovery live: {:?}; unreachable: {:?}. Screen:\n{}",
            found
                .live
                .iter()
                .map(|session| (&session.session_id, &session.working_directory))
                .collect::<Vec<_>>(),
            found.unreachable,
            s.snapshot()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    s.send("message the other session\r");
    s.wait_for("SENT_TO_PEER", EXIT);
    let bodies = server.chat_bodies();
    assert!(
        bodies[1].to_string().contains(&peer_id),
        "the sessions tool listed the peer (peer open: {}, stopped by: {:?}, connections: \
         {:?}): {}",
        peer.is_open(),
        peer.stopped_by(),
        peer.connections(),
        bodies[1]
    );

    let start = Instant::now();
    let message = loop {
        if let Some(message) = peer_mailbox.try_recv() {
            break message;
        }
        // The mock model says SENT_TO_PEER whatever `message_session`
        // answered, so the answer itself is what explains a miss.
        assert!(
            start.elapsed() < EXIT,
            "the peer never received the message (peer open: {}, stopped by: {:?}, \
             connections: {:?}); message_session answered: {}",
            peer.is_open(),
            peer.stopped_by(),
            peer.connections(),
            bodies[2]["messages"]
                .as_array()
                .and_then(|messages| messages.last())
                .map_or_else(
                    || bodies[2].to_string(),
                    |result| result["content"].to_string()
                )
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(message.body.sent, "PING_FROM_TUI");
    let sender = match message.from {
        hrdr_agent::Origin::Peer(sender, _) => sender,
        other => panic!("the delivered message must carry its sender, got {other:?}"),
    };
    // Polled: under a loaded parallel run a live session's probe can miss its
    // deadline. Other tests' sessions share the directory and can share an id,
    // so the cwd names the session here: the id the receiver reports is the
    // one the message was signed under, which can be the id from before the
    // sender's first turn renamed its registration.
    let start = Instant::now();
    let target = loop {
        let live = rt.block_on(peer.discover()).unwrap();
        if let Some(target) = live
            .iter()
            .find(|session| session.working_directory == sender.cwd)
        {
            break target.clone();
        }
        assert!(
            start.elapsed() < EXIT,
            "the TUI session ({:?} in {:?}) never became discoverable; discovery saw: {:?}",
            sender.session_id,
            sender.cwd,
            live.iter()
                .map(|session| (&session.session_id, &session.working_directory))
                .collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(
        rt.block_on(peer.send(&target, "PONG_FROM_PEER".into()))
            .unwrap(),
        SendStatus::Accepted
    );
    // The wake is the TUI's fourth model request, carrying the reply. Polled
    // on the server, not read off the screen: `visible` strips escapes rather
    // than emulating a terminal, so text the renderer writes around cells
    // it skips as unchanged need not appear whole in the stream.
    let start = Instant::now();
    while server.chat_bodies().len() < 4 {
        assert!(
            start.elapsed() < EXIT,
            "the peer's reply never woke the TUI. Screen:\n{}",
            s.snapshot()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let last = server.chat_bodies().last().unwrap().to_string();
    assert!(last.contains("PONG_FROM_PEER"), "{last}");
    assert!(last.contains("not human input"), "{last}");

    s.send("\x11");
    let status = s.wait_exit(EXIT);
    assert!(status.success(), "clean exit. Screen:\n{}", s.snapshot());
    let start = Instant::now();
    while rt
        .block_on(peer.discover())
        .unwrap()
        .iter()
        .any(|session| session.working_directory == sender.cwd)
    {
        assert!(
            start.elapsed() < EXIT,
            "the exited session is still discoverable"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    rt.block_on(peer.close());
    Ok(())
}

/// 12c. Two live TUIs — two real hrdr processes. One that nobody has typed into
///      yet is found and messaged by the other's model, and is woken with the
///      message, marked as coming from the sender's session rather than a human.
#[test]
fn two_live_tuis_message_each_other() -> Result<(), String> {
    use hrdr_agent::messaging::Messaging;
    use hrdr_tools::local_ipc::UserDirectory;

    if skip_for_want_of_a_pty() {
        return Ok(());
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    // Only looks: it finds the receiver by its project directory, and sends
    // nothing — the message goes from one hrdr to the other.
    let observer = rt
        .block_on(Messaging::start(
            UserDirectory::open().unwrap(),
            format!("pty-observer-{}", std::process::id()),
            "pty observer".into(),
            "/pty-observer".into(),
            hrdr_agent::Mailbox::new(),
        ))
        .unwrap();
    let text = |id: &str, reply: &str| {
        Chat::Sse(vec![
            text_chunk(id, reply),
            stop_chunk(id),
            "[DONE]".to_string(),
        ])
    };
    let place = |s: &Session| {
        s._project
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    };

    let receiver_server = MockServer::start(vec![text("b1", "RECEIVER_WOKEN")]);
    let trace_dir = tempfile::tempdir().expect("temp wake trace dir");
    let trace_file = trace_dir.path().join("wake-trace.log");
    let trace_path = trace_file.to_string_lossy().into_owned();
    let mut receiver = Session::spawn_with_env(
        &receiver_server.base_url(),
        &[("HRDR_MESSAGING_TRACE_FILE", trace_path.as_str())],
    );
    receiver.wait_for("mock-model", BOOT);
    let receiver_place = place(&receiver);
    let start = Instant::now();
    let target = loop {
        if let Some(target) = rt
            .block_on(observer.discover())
            .unwrap()
            .into_iter()
            .find(|session| session.working_directory.contains(&receiver_place))
        {
            break target;
        }
        assert!(
            start.elapsed() < EXIT,
            "the untouched receiver was never published. Screen:\n{}",
            receiver.snapshot()
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(
        target.session_id.starts_with("new-"),
        "an untouched session is published under its provisional id: {target:?}"
    );

    let send_args = serde_json::json!({
        "session_id": target.session_id,
        "cwd": target.working_directory,
        "message": "HELLO_FROM_THE_OTHER_TUI",
    })
    .to_string();
    let sender_server = MockServer::start(vec![
        Chat::Sse(vec![
            tool_start_chunk("a1", "call-a1", "session_message"),
            tool_args_chunk("a1", &send_args),
            tool_calls_stop_chunk("a1"),
            "[DONE]".to_string(),
        ]),
        text("a2", "SENDER_DONE"),
    ]);
    let mut sender = Session::spawn(&sender_server.base_url());
    sender.wait_for("mock-model", BOOT);
    sender.send("say hello to the other session\r");
    sender.wait_for("SENDER_DONE", EXIT);
    // The tool's own result, not the whole request: the request also carries
    // the `session_message` schema, whose description mentions "accepted", so a
    // substring check on it would pass whatever the tool answered.
    let sender_requests = sender_server.chat_bodies();
    assert!(
        sender_requests.len() >= 2,
        "expected a second sender request carrying the tool result: {sender_requests:?}"
    );
    let answered = sender_requests[1]["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == "call-a1")
        .and_then(|message| message["content"].as_str())
        .unwrap_or_else(|| panic!("no tool result for call-a1: {}", sender_requests[1]))
        .to_string();
    assert!(
        answered.contains("\"status\":\"accepted\""),
        "session_message answered: {answered}"
    );

    // The receiver's first model request is the wake, carrying the message.
    let start = Instant::now();
    while receiver_server.chat_bodies().is_empty() {
        // Whether the receiver still answers, and at which endpoint, says which
        // side lost the message: a runtime that closed or was replaced, or a
        // live TUI that never acted.
        if start.elapsed() >= EXIT {
            let wake_trace = match std::fs::read_to_string(&trace_file) {
                Ok(text) if text.trim().is_empty() => "<empty>".to_string(),
                Ok(text) => text,
                Err(error) => format!("<unavailable: {error}>"),
            };
            panic!(
                "the message never woke the receiver (sender's session_message answered: \
                 {answered}; receiver now: {}).\nWake trace:\n{wake_trace}\nScreen:\n{}",
                rt.block_on(observer.discover_detailed()).map_or_else(
                    |error| format!("discovery failed: {error}"),
                    |found| format!(
                        "messaged {:?}; live: {:?}; unreachable: {:?}",
                        target.endpoint, found.live, found.unreachable
                    )
                ),
                receiver.snapshot()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let woke = receiver_server.chat_bodies()[0].to_string();
    assert!(woke.contains("HELLO_FROM_THE_OTHER_TUI"), "{woke}");
    assert!(woke.contains("not human input"), "{woke}");
    assert!(
        woke.contains(&place(&sender)),
        "the sender is named by its own session: {woke}"
    );

    receiver.wait_for("RECEIVER_WOKEN", EXIT);
    for session in [&mut sender, &mut receiver] {
        session.send("\x11");
        assert!(session.wait_exit(EXIT).success(), "clean exit");
    }
    rt.block_on(observer.close());
    Ok(())
}

/// 12b. A live TUI that starts a new session stops publishing the old one and
///      publishes the new one under a fresh id; quitting it while a turn runs
///      reports the peer messages it never delivered — those still waiting on
///      its mailbox.
#[test]
fn a_switched_tui_session_republishes_and_its_exit_reports_undelivered_messages()
-> Result<(), String> {
    use hrdr_agent::messaging::{
        Messaging,
        SendStatus,
    };
    use hrdr_tools::local_ipc::{
        SessionDescriptor,
        UserDirectory,
    };

    if skip_for_want_of_a_pty() {
        return Ok(());
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let peer = rt
        .block_on(Messaging::start(
            UserDirectory::open().unwrap(),
            format!("pty-switch-peer-{}", std::process::id()),
            "pty switch peer".into(),
            "/pty-switch-peer".into(),
            hrdr_agent::Mailbox::new(),
        ))
        .unwrap();
    let text =
        |id: &str, reply: &str| vec![text_chunk(id, reply), stop_chunk(id), "[DONE]".to_string()];
    let (release, released) = std::sync::mpsc::channel();
    let server = MockServer::start(vec![
        Chat::Sse(text("s1", "FIRST_SESSION_REPLY")),
        Chat::Gated(released, text("s2", "SECOND_SESSION_REPLY")),
    ]);
    let mut s = Session::spawn(&server.base_url());
    // Every test's sessions share the discovery directory; the project
    // directory's unique name picks out this TUI's.
    let place = s
        ._project
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let published = |peer: &Messaging| -> Vec<SessionDescriptor> {
        rt.block_on(peer.discover())
            .unwrap()
            .into_iter()
            .filter(|session| session.working_directory.contains(&place))
            .collect()
    };
    let poll = |what: &str, mut done: Box<dyn FnMut() -> bool + '_>| {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < EXIT, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };

    // A session is published as it opens, under a provisional `new-<pid>` id,
    // and renamed in place when its first message gives it one of its own.
    let own = |session: &SessionDescriptor| !session.session_id.starts_with("new-");
    s.wait_for("mock-model", BOOT);
    let start = Instant::now();
    while !published(&peer).iter().any(|session| !own(session)) {
        // A start that failed says so on screen, and is not retried until the
        // session gets an id: show it, and what discovery saw, rather than only
        // that the wait ran out.
        if start.elapsed() >= EXIT {
            // A failed start reports through a toast, which can be gone from the
            // final screen; the raw stream still holds it.
            // ConPTY rewrites only changed cells, so the words of a redrawn
            // line can arrive apart: search the escape-stripped stream for the
            // distinctive word rather than the whole phrase.
            let text = visible(&grab(&s.screen));
            let notice = text.find("unavailable").map(|at| {
                let mut from = at.saturating_sub(120);
                while !text.is_char_boundary(from) {
                    from -= 1;
                }
                text[from..].chars().take(400).collect::<String>()
            });
            panic!(
                "the untouched session was never published provisionally; discovery saw \
                 {:?}\nmessaging notice in the stream: {notice:?}\nscreen:\n{}",
                rt.block_on(peer.discover_detailed())
                    .map(|found| (found.live, found.unreachable)),
                s.snapshot()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    s.send("first\r");
    s.wait_for("FIRST_SESSION_REPLY", EXIT);
    let mut first = None;
    poll(
        "the first session to be published under its own id",
        Box::new(|| {
            first = published(&peer).into_iter().find(own);
            first.is_some()
        }),
    );
    let first = first.unwrap();

    s.send("/new\r");
    poll(
        "the replaced session to leave discovery",
        Box::new(|| {
            !published(&peer)
                .iter()
                .any(|session| session.session_id == first.session_id)
        }),
    );

    s.send("second\r");
    let mut second = None;
    poll(
        "the new session to be published under a fresh id",
        Box::new(|| {
            second = published(&peer)
                .into_iter()
                .find(|session| own(session) && session.session_id != first.session_id);
            second.is_some()
        }),
    );
    let second = second.unwrap();
    poll(
        "the new session's turn to reach the model",
        Box::new(|| server.chat_bodies().len() == 2),
    );
    for text in ["QUEUED_BEHIND_THE_TURN", "LEFT_IN_THE_INBOX"] {
        match rt.block_on(peer.send(&second, text.into())) {
            Ok(status) => assert_eq!(status, SendStatus::Accepted),
            // Whether the target still publishes itself tells a receiver
            // that stopped serving from one that dropped this one exchange.
            Err(error) => panic!(
                "sending {text:?} failed: {error}\nthis project's sessions afterwards: {:?}\nscreen:\n{}",
                published(&peer)
                    .iter()
                    .map(|session| &session.session_id)
                    .collect::<Vec<_>>(),
                s.snapshot()
            ),
        }
    }

    // The turn is still held at the model, so neither message runs.
    s.send("\x11");
    assert!(s.wait_exit(EXIT).success(), "clean exit");
    // The report is the last thing written before exit, and the terminal
    // relays it after the process is gone (ConPTY renders asynchronously), so
    // it gets the whole budget rather than `wait_for`'s post-exit drain.
    let report = "2 peer message(s) were not delivered before exit";
    let start = Instant::now();
    while !s.snapshot().contains(report) {
        if start.elapsed() > EXIT {
            let raw = grab(&s.screen).clone();
            let tail: String = raw
                .chars()
                .rev()
                .take(1500)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            panic!(
                "no exit report. Screen:\n{}\nraw tail: {tail:?}",
                s.snapshot()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(release);
    assert_eq!(server.chat_bodies().len(), 2, "no turn ran for a peer");
    rt.block_on(peer.close());
    Ok(())
}

/// 13. The terminal title reaches the terminal: an OSC title sequence carrying
///     the status emoji and the working directory's name, on every platform
///     (on Windows through ConPTY, which re-emits a console title as OSC).
#[test]
fn the_terminal_title_names_the_status_and_directory() -> Result<(), String> {
    if skip_for_want_of_a_pty() {
        return Ok(());
    }
    let server = MockServer::start(vec![]);
    let mut s = Session::spawn(&server.base_url());
    s.wait_for("mock-model", BOOT);
    let place = s
        ._project
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let expected = format!("💤 {place}");
    let start = Instant::now();
    loop {
        let raw = grab(&s.screen).clone();
        if raw.contains(&format!("\u{1b}]0;{expected}"))
            || raw.contains(&format!("\u{1b}]2;{expected}"))
        {
            break;
        }
        assert!(
            start.elapsed() < EXIT,
            "no OSC title {expected:?} in the terminal output: {:?}",
            raw.match_indices("\u{1b}]")
                .map(|(at, _)| raw[at..].chars().take(60).collect::<String>())
                .collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    s.send("\x11");
    assert!(s.wait_exit(EXIT).success());
    Ok(())
}
