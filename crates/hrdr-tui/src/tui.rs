//! The terminal driver: owns the ratatui `Terminal` + the crossterm event loop,
//! translating input into [`App`] method calls and rendering `App` state. This
//! is the only place tied to the terminal — `App` itself carries no terminal
//! I/O or renderer types, so another frontend can drive the same `App` with its
//! own loop + renderer.

use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::cursor::SetCursorStyle;
use crossterm::event::{Event, EventStream};
use crossterm::execute;
use crossterm::terminal::SetTitle;
use futures_util::StreamExt;

use crate::app::{
    Action, App, LISTENING_TICK, TickRate, draft_for_editor, draft_from_editor, run_editor,
};
use crate::{Tui, resume_terminal, suspend_terminal, ui};

/// Tell the terminal what the cursor should look like, when it changes.
///
/// The editor already places the real cursor (`Frame::set_cursor_position`), so
/// this only picks its *shape*: a blinking bar while inserting text, a blinking
/// block otherwise (vim's Normal mode). Terminals often default to a steady
/// cursor, which is why it has to be asked for. Emitted only on a change — an
/// escape sequence per frame would be noise.
fn sync_cursor<W: std::io::Write>(
    out: &mut W,
    insert: bool,
    last: &mut Option<bool>,
) -> Result<()> {
    if *last == Some(insert) {
        return Ok(());
    }
    let style = if insert {
        SetCursorStyle::BlinkingBar
    } else {
        SetCursorStyle::BlinkingBlock
    };
    execute!(out, style)?;
    *last = Some(insert);
    Ok(())
}

fn sync_title<W: std::io::Write>(
    out: &mut W,
    title: String,
    last: &mut Option<String>,
) -> Result<()> {
    if last.as_deref() == Some(title.as_str()) {
        return Ok(());
    }
    execute!(out, SetTitle(title.clone()))?;
    *last = Some(title);
    Ok(())
}

#[cfg(test)]
mod tests {
    /// A frame woken only by agent messages waits out the rest of the frame
    /// interval since the last draw; the first frame, input and animation
    /// never wait, and a message after the interval draws at once.
    #[test]
    fn message_frames_are_paced_to_the_frame_interval() {
        use super::{Duration, Instant, defer_message_frame};
        let interval = Duration::from_millis(crate::ui::SPINNER_FRAME_MS);
        let drawn = Instant::now();
        let soon = drawn + interval / 4;
        assert_eq!(
            defer_message_frame(true, None, soon),
            None,
            "the first frame"
        );
        assert_eq!(defer_message_frame(false, Some(drawn), soon), None, "input");
        assert_eq!(
            defer_message_frame(true, Some(drawn), soon),
            Some(drawn + interval),
            "a message burst inside the interval"
        );
        assert_eq!(
            defer_message_frame(true, Some(drawn), drawn + interval),
            None,
            "a message burst once the interval has passed"
        );
    }

    use super::edited_file_message;

    #[test]
    fn edited_file_path_style_preserves_raw_path() {
        let raw = r"nested\literal/file.md";
        let path = std::path::PathBuf::from(raw);
        for (style, windows_label) in [
            (true, "nested/literal/file.md"),
            (false, r"nested\literal\file.md"),
        ] {
            let label = if cfg!(windows) { windows_label } else { raw };
            assert_eq!(edited_file_message(&path, style), format!("edited {label}"));
            assert_eq!(path.as_os_str(), std::ffi::OsStr::new(raw));
        }
    }
}

pub(crate) enum Wake {
    Input(Option<std::io::Result<Event>>),
    Message(crate::app::TurnMsg),
    Animation,
}

/// The event wait the headless rendering tests drive: the terminal driver's,
/// without frame pacing.
#[cfg(test)]
pub(crate) async fn wait_for_event(
    app: &App,
    events: &mut (impl futures_util::Stream<Item = std::io::Result<Event>> + Unpin),
    rx: &mut tokio::sync::mpsc::Receiver<crate::app::TurnMsg>,
    ticker: &mut tokio::time::Interval,
) -> Wake {
    wait_for_event_until(app, events, rx, ticker, None).await
}

/// [`wait_for_event`], also waking at `deferred_frame`: the moment a frame
/// [`defer_message_frame`] held back is due.
pub(crate) async fn wait_for_event_until(
    app: &App,
    events: &mut (impl futures_util::Stream<Item = std::io::Result<Event>> + Unpin),
    rx: &mut tokio::sync::mpsc::Receiver<crate::app::TurnMsg>,
    ticker: &mut tokio::time::Interval,
    deferred_frame: Option<Instant>,
) -> Wake {
    let deferred = async {
        match deferred_frame {
            Some(at) => tokio::time::sleep_until(at.into()).await,
            None => std::future::pending().await,
        }
    };
    let rate = app.tick_rate();
    tokio::select! {
        event = events.next() => Wake::Input(event),
        Some(msg) = rx.recv() => Wake::Message(msg),
        // An offscreen logo must not keep an idle transcript redrawing.
        _ = ticker.tick(), if rate == TickRate::Animated => Wake::Animation,
        () = tokio::time::sleep(LISTENING_TICK), if rate == TickRate::Listening => Wake::Animation,
        () = deferred => Wake::Animation,
    }
}

/// The ticker of animated frames. It goes unpolled while nothing is animated,
/// which can be days, and must not make up for the frames it missed.
pub(crate) fn animation_ticker() -> tokio::time::Interval {
    let mut ticker = tokio::time::interval(Duration::from_millis(ui::SPINNER_FRAME_MS));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker
}

/// Clear the terminal when the app asks for a full repaint — a reload that
/// changed the glyph set or colour depth — then let the caller draw.
///
/// The flag alone only tells the app's own bookkeeping that a substitution
/// happened; the cells from the previous frame are still on the terminal, and
/// ratatui's diff will not touch them. Taking the flag and clearing the backend
/// is the pair that makes the next frame start from a blank screen, which is why
/// this is a function of both the app and the terminal rather than two statements
/// at the top of the loop.
pub(crate) fn begin_frame<B: ratatui::backend::Backend>(
    app: &mut App,
    terminal: &mut ratatui::Terminal<B>,
) -> Result<()>
where
    B::Error: std::error::Error + Send + Sync + 'static,
{
    if app.take_repaint() {
        terminal.clear()?;
    }
    Ok(())
}

/// When a frame woken only by agent messages may be drawn: `None` now, or the
/// moment one frame interval after the last draw. A fast endpoint delivers a
/// burst every few milliseconds, and drawing after each one re-renders the
/// whole growing reply far more often than anyone can see; input and
/// animation still draw at once.
fn defer_message_frame(
    woken_by_messages: bool,
    last_draw: Option<Instant>,
    now: Instant,
) -> Option<Instant> {
    let due = last_draw? + Duration::from_millis(ui::SPINNER_FRAME_MS);
    (woken_by_messages && now < due).then_some(due)
}

/// The terminal's input. On Windows under a modern console host it is read
/// as VT sequences (see `vt_input`), which is what lets a bracketed paste
/// arrive as one paste; everywhere else crossterm reads it. If the VT reader
/// cannot start, crossterm's — what every host used before — takes over.
fn input_events()
-> std::pin::Pin<Box<dyn futures_util::Stream<Item = std::io::Result<Event>> + Send>> {
    #[cfg(windows)]
    if crate::vt_input::modern_console_host()
        && let Ok(input) = crate::vt_input::VtInput::start()
    {
        return Box::pin(input);
    }
    Box::pin(EventStream::new())
}

/// Run the line hrdr was launched with through the same routing `Enter` takes.
/// `None` — the ordinary launch, with no command line — does nothing.
///
/// A free function so a test can drive the call `run_loop` makes; the e2e helpers
/// otherwise bypass it by calling [`App::submit_startup_input`] themselves.
pub(crate) fn dispatch_launch_command(app: &mut App, command: Option<String>) -> Action {
    match command {
        Some(input) => app.submit_startup_input(input),
        None => Action::None,
    }
}

/// Drive `app` against the terminal until it quits: draw, then await terminal
/// input, agent messages, config-file changes, or a spinner tick.
pub(crate) async fn run_loop(
    app: &mut App,
    terminal: &mut Tui,
    command: Option<String>,
    start_runtime: bool,
    retention_activity: &crate::RetentionActivity,
) -> Result<()> {
    if start_runtime {
        // The endpoint health check, the context-window probe (the status bar's
        // gauge and the auto-compaction threshold) and the `session_start` hooks,
        // in the background — held until startup auto-resume has settled which
        // session they are about.
        app.spawn_startup_checks();
    }
    let mut events = input_events();
    let mut rx = app.rx.take().expect("run_loop called once");
    // Periodic wake so the inference spinner animates between tokens.
    let mut ticker = animation_ticker();
    // Shared config watch (directory events plus the 2 s stamp poll); pings
    // arrive as TurnMsg::ConfigChanged. Kept alive for the loop.
    let _config_watch = app.start_config_watch();
    // The editor's insert state drives the cursor shape (see `sync_cursor`).
    // `None` forces the first frame to emit it.
    let mut cursor_insert: Option<bool> = None;
    let mut terminal_title_sent: Option<String> = None;
    // Frame pacing for message-only wakes — see `defer_message_frame`.
    let mut last_draw: Option<Instant> = None;
    let mut woken_by_messages = false;
    // Whether the next loop iteration needs to paint a frame. Starts true for
    // the initial draw; pointer motion that leaves the hovered rect unchanged
    // leaves this false so idle mouse sweeps cost zero redraws.
    let mut dirty = true;
    // The prompt cache has a minutes-long lifetime, so a several-second poll is
    // ample and keeps the idle path cheap.
    let mut next_cache_expiry_check = Instant::now() + Duration::from_secs(5);
    let trace_messaging = App::messaging_trace_enabled();
    let mut trace_next_wait = trace_messaging;
    if trace_messaging {
        App::trace_messaging_wake("run_loop started");
    }

    // A command handed to hrdr on the command line (`hrdr /new`, `hrdr /model`,
    // `hrdr '!git status'`) runs here — after the session is up and any auto-resume
    // has happened, so `/new` starts from a real session and `/resume` has one to
    // pick from, and *before* the first frame, so the picker a command opens is
    // already on screen when the terminal first paints.
    //
    // It goes through `submit_input`, the same path `Enter` takes: the command line
    // gets whatever the input box gets, and neither has to know what the other
    // supports. A launch MESSAGE is the exception when a refused-default picker is
    // open: `submit_startup_input` holds it there, so that message is not sent on
    // the identity the account just refused. The promise covers the held
    // message, not every first turn: a local command that starts one still does
    // — `/init`, `/goal` and `/compact` open a turn, and a `!command` finishing
    // wakes the model through `maybe_deliver_background` like any other
    // background result.
    match dispatch_launch_command(app, command) {
        Action::OpenEditor => {
            retention_activity.set_busy(true);
            open_in_editor(app, terminal).await?;
            retention_activity.note_user_input();
        }
        Action::OpenFile(path) => {
            retention_activity.set_busy(true);
            open_file_in_editor(app, terminal, &path).await?;
            retention_activity.note_user_input();
        }
        Action::Redraw if !hrdr_tools::process_groups_ended() => terminal.clear()?,
        Action::Redraw => {}
        // A launch line cannot ask for a flush; the chord is a key.
        Action::Flush | Action::None => {}
    }

    loop {
        // A detached sub-agent that finished while the agent was idle wakes it,
        // so its result reaches the model without waiting for the user to type.
        app.maybe_deliver_background();
        // Keep this session's peer registration current, and wake (or queue
        // behind the running turn) the next message another session sent.
        app.sync_messaging();
        app.maybe_deliver_peer();
        // Backstop for a turn that ended to wait on background work that never
        // delivers: nudge the model after the idle-wait interval.
        app.maybe_idle_nudge_at(Instant::now());
        // A warning or error the subscriber captured since the last frame is
        // never drawn over the alt screen; toast it and let `/errors` show it.
        dirty |= app.poll_error_log();
        // Flush any debounced watched-file changes whose quiet window elapsed.
        dirty |= app.flush_due_file_watch(Instant::now());
        // Compact an idle session while its prompt cache is still warm, so the
        // next turn sends a summary instead of re-reading the whole history.
        if Instant::now() >= next_cache_expiry_check {
            app.maybe_compact_expiring_cache();
            next_cache_expiry_check = Instant::now() + Duration::from_secs(5);
        }
        // A turn that caught a tool panic ran through the process-global panic
        // hook, which left the alt screen and dropped raw mode before
        // `catch_unwind` recovered. Re-enter before drawing, or every frame from
        // here on paints onto the normal screen with input handling broken.
        // A signal is ending the process and the terminal is being handed back:
        // draw no more.
        let ending = hrdr_tools::process_groups_ended();
        if !ending && app.take_terminal_lost() {
            resume_terminal(terminal).await?;
            terminal.clear()?;
            terminal_title_sent = None;
            dirty = true;
        }
        let now = Instant::now();
        let deferred_frame = if dirty {
            defer_message_frame(woken_by_messages && !app.should_quit, last_draw, now)
        } else {
            None
        };
        if !ending && dirty && deferred_frame.is_none() {
            // A glyph or colour-depth change substitutes cells the last frame already
            // painted, and ratatui's diff only follows what the widgets changed: a
            // wide rune's trailing cell would survive the switch. Paint from a blank
            // screen instead.
            begin_frame(app, terminal)?;
            crate::cursor_backend::draw_frame(terminal, |f| ui::draw(f, app))?;
            last_draw = Some(now);
            dirty = false;
            sync_title(
                terminal.backend_mut(),
                app.terminal_title(),
                &mut terminal_title_sent,
            )?;
            sync_cursor(
                terminal.backend_mut(),
                app.editor.is_insert(),
                &mut cursor_insert,
            )?;
        }
        if app.should_quit {
            if trace_messaging {
                App::trace_messaging_wake("run_loop should_quit");
            }
            retention_activity.set_busy(true);
            app.shutdown_messaging().await;
            // Reap a turn cancelled on the quit path first: awaiting the aborted
            // task drops its future and releases the agent lock, so the save
            // below can't lose the race and skip. Then the final save — a
            // backstop for the idle-quit paths too, with no "next autosave" to
            // catch it since the app is exiting. `save_session`'s own
            // is-there-anything-to-save guard keeps this a no-op when there's
            // nothing new, so it never double-writes.
            //
            // The exit is deliberate: `save_on_graceful_exit` aborts the
            // background work this process was running and records the clean
            // shutdown, so a later resume does not report it as lost to a crash.
            app.reap_cancelled_turn().await;
            let _ = app.save_on_graceful_exit().await;
            // `session_end` hooks run after the final save, awaited (each
            // hook's timeout bounds the wait) — a spawned task would be
            // killed when the process exits right after.
            app.run_session_end_hooks().await;
            break;
        }

        retention_activity.set_busy(app.is_retention_busy());
        let traced_wait = trace_next_wait;
        if traced_wait {
            App::trace_messaging_wake(format_args!(
                "run_loop enter wait_for_event_until spinner_live={} deferred_frame={} running={} pending_peer={}",
                app.spinner_live(),
                deferred_frame.is_some(),
                app.running(),
                app.messaging_pending_count()
            ));
            trace_next_wait = false;
        }
        let next_wake = app.next_event_wake(deferred_frame);
        let wake = wait_for_event_until(app, &mut events, &mut rx, &mut ticker, next_wake).await;
        woken_by_messages = matches!(wake, Wake::Message(_));
        match wake {
            Wake::Input(maybe_ev) => {
                if trace_messaging {
                    match &maybe_ev {
                        Some(Err(error)) => App::trace_messaging_wake(format_args!(
                            "run_loop exit wait_for_event_until wake=Input(err: {error})"
                        )),
                        None => App::trace_messaging_wake(
                            "run_loop exit wait_for_event_until wake=Input(eof)",
                        ),
                        Some(Ok(event)) if traced_wait => {
                            let kind = match event {
                                Event::Key(_) => "key",
                                Event::Mouse(_) => "mouse",
                                Event::Paste(_) => "paste",
                                _ => "other",
                            };
                            App::trace_messaging_wake(format_args!(
                                "run_loop exit wait_for_event_until wake=Input({kind})"
                            ));
                        }
                        Some(Ok(_)) => {}
                    }
                }
                match maybe_ev {
                    Some(Ok(Event::Key(key))) => {
                        dirty = true;
                        retention_activity.note_user_input();
                        app.note_idle_nudge_activity();
                        match app.on_key(key) {
                            // Leaving the alt screen for `$EDITOR` resets the cursor
                            // shape; forget ours so the next frame asks for it again.
                            Action::OpenEditor => {
                                retention_activity.set_busy(true);
                                open_in_editor(app, terminal).await?;
                                retention_activity.note_user_input();
                                cursor_insert = None;
                                terminal_title_sent = None;
                            }
                            Action::OpenFile(path) => {
                                retention_activity.set_busy(true);
                                open_file_in_editor(app, terminal, &path).await?;
                                retention_activity.note_user_input();
                                cursor_insert = None;
                                terminal_title_sent = None;
                            }
                            Action::Redraw if !hrdr_tools::process_groups_ended() => {
                                terminal.clear()?;
                            }
                            Action::Redraw => {}
                            // Ctrl+Enter: send what is typed and deliver the
                            // queued messages now. Awaited here because the
                            // event loop is what can drive it (the app has to
                            // reap the turn it interrupted before relaunching).
                            Action::Flush => app.interrupt_and_flush().await,
                            Action::None => {}
                        }
                    }
                    Some(Ok(Event::Mouse(m))) => {
                        if m.kind != crossterm::event::MouseEventKind::Moved {
                            retention_activity.note_user_input();
                            app.note_idle_nudge_activity();
                        }
                        if app.on_mouse(m) {
                            dirty = true;
                        }
                    }
                    Some(Ok(Event::Paste(text))) => {
                        dirty = true;
                        retention_activity.note_user_input();
                        app.note_idle_nudge_activity();
                        app.on_paste(&text);
                    }
                    Some(Ok(Event::Resize(cols, rows))) => {
                        app.clear_hover_if_oob(cols, rows);
                        dirty = true;
                    }
                    Some(Ok(_)) => {
                        dirty = true;
                    }
                    Some(Err(_)) | None => break,
                }
            }
            Wake::Message(msg) => {
                dirty = true;
                let mut saw_messaging = trace_messaging && app.trace_messaging_turn_msg(&msg);
                app.on_turn_msg(msg);
                // Drain any further messages that arrived in the same burst so
                // fast-streaming endpoints don't cause 100+ full redraws/sec —
                // all buffered tokens are folded into state before the next draw.
                while let Ok(msg) = rx.try_recv() {
                    if trace_messaging && app.trace_messaging_turn_msg(&msg) {
                        saw_messaging = true;
                    }
                    app.on_turn_msg(msg);
                }
                if saw_messaging {
                    trace_next_wait = true;
                } else if traced_wait {
                    App::trace_messaging_wake(
                        "run_loop exit wait_for_event_until wake=Message(other)",
                    );
                }
            }
            Wake::Animation => {
                dirty = true;
                if traced_wait {
                    App::trace_messaging_wake("run_loop exit wait_for_event_until wake=Animation");
                }
            }
        }
    }
    Ok(())
}

/// Never returns once a signal is ending the process: nothing more is started.
async fn wait_if_ending() {
    if hrdr_tools::process_groups_ended() {
        std::future::pending::<()>().await;
    }
}

/// Hand the input buffer to `$EDITOR`/`$VISUAL`, then read it back.
///
/// The draft is written to a randomly-named temporary file created by
/// [`tempfile::Builder`], which gives it 0600 permissions on Unix so other
/// local users cannot read prompt content that may include pasted secrets.
/// The unpredictable name also prevents symlink-planting attacks that a
/// guessable `hrdr-input-<pid>.md` path would allow.  The `.md` suffix is
/// preserved so editors detect markdown for syntax highlighting.
async fn open_in_editor(app: &mut App, terminal: &mut Tui) -> Result<()> {
    // Random name, 0600 perms (tempfile's platform default), `.md` extension.
    let mut named = tempfile::Builder::new()
        .prefix("hrdr-input-")
        .suffix(".md")
        .tempfile()?;
    // Write the draft through the already-open fd before the editor opens it.
    use std::io::Write as _;
    named.write_all(draft_for_editor(&app.editor.content()).as_bytes())?;
    named.flush()?;
    let path = named.path().to_path_buf();

    let jailed = app.session_jailed();
    suspend_terminal(terminal)?;
    wait_if_ending().await;
    let status = run_editor(&path, jailed);
    resume_terminal(terminal).await?;
    terminal.clear()?;

    match status {
        Ok(_) => {
            if let Ok(text) = std::fs::read_to_string(&path) {
                app.editor.set_content(&draft_from_editor(&text));
            }
        }
        Err(e) => app.system(format!("editor failed: {e}")),
    }
    // `named` drop closes the fd and deletes the temp file.
    drop(named);
    Ok(())
}

/// Open an arbitrary file in `$EDITOR` (from `/edit <file>`), suspending the TUI
/// for the duration. The file may not exist yet — the editor creates it.
async fn open_file_in_editor(
    app: &mut App,
    terminal: &mut Tui,
    path: &std::path::Path,
) -> Result<()> {
    let jailed = app.session_jailed();
    suspend_terminal(terminal)?;
    wait_if_ending().await;
    let status = run_editor(path, jailed);
    resume_terminal(terminal).await?;
    terminal.clear()?;
    match status {
        Ok(_) => app.system(edited_file_message(path, app.unix_style_paths())),
        Err(e) => app.system(format!("editor failed: {e}")),
    }
    Ok(())
}

fn edited_file_message(path: &std::path::Path, unix_style_paths: bool) -> String {
    format!(
        "edited {}",
        hrdr_tools::display_path(path, unix_style_paths)
    )
}

#[cfg(test)]
mod cursor_tests {
    use super::sync_cursor;

    /// The cursor blinks: a bar while inserting text, a block otherwise (vim's
    /// Normal mode). The escape is emitted only when the shape changes — one per
    /// frame would be noise on the wire.
    ///
    /// Regression: nothing ever asked for a shape, so the cursor kept whatever
    /// the terminal defaulted to, which is usually steady.
    #[test]
    fn the_cursor_style_is_emitted_on_change_only() {
        // DECSCUSR: 5 = blinking bar, 1 = blinking block.
        const BLINKING_BAR: &str = "\x1b[5 q";
        const BLINKING_BLOCK: &str = "\x1b[1 q";

        let mut out: Vec<u8> = Vec::new();
        let mut last = None;

        // First frame always emits, whatever the state.
        sync_cursor(&mut out, true, &mut last).unwrap();
        assert_eq!(String::from_utf8(out.clone()).unwrap(), BLINKING_BAR);
        assert_eq!(last, Some(true));

        // Unchanged: nothing on the wire.
        out.clear();
        sync_cursor(&mut out, true, &mut last).unwrap();
        assert!(out.is_empty(), "re-emitted an unchanged cursor style");

        // Leaving insert switches to a blinking block.
        sync_cursor(&mut out, false, &mut last).unwrap();
        assert_eq!(String::from_utf8(out.clone()).unwrap(), BLINKING_BLOCK);
        assert_eq!(last, Some(false));

        // …and back.
        out.clear();
        sync_cursor(&mut out, true, &mut last).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), BLINKING_BAR);
    }
}
