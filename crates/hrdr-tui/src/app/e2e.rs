//! End-to-end TUI tests.
//!
//! These drive a real [`App`] against a **mock OpenAI-compatible server** — no
//! network, no live model — through the same seams the event loop uses
//! (`on_key` for input, `on_turn_msg` for streamed agent events), then render to
//! a ratatui [`TestBackend`] and assert on the visible buffer. It's a child
//! module of `app`, so it reaches `App`'s private methods and fields directly.

use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Position;
use ratatui::style::Color;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use super::{Action, App, Entry, EntryKind, LoginModal, StatusBarMode, TurnMsg};
use crate::ui;
use hrdr_agent::AgentConfig;

mod agent_panes;
mod ask;
mod attachments;
mod background;
mod chrome;
mod commands;
mod compaction;
mod completion;
mod display;
mod file_watch;
mod goal;
mod harness;
mod header;
mod hub;
mod jail;
mod keys;
mod messaging;
mod mock_hub;
mod mock_server;
mod models;
mod mouse;
mod notices;
mod persistence;
mod popups;
mod queue;
mod quota;
mod refused_default;
mod reload;
mod resume;
mod scroll;
mod startup;
mod statusline;
mod title;
mod todo_panel;
mod tool_groups;
mod transcript;
mod turns;
mod usage;
mod user_shell;

use harness::{
    Harness, OFFLINE_ENDPOINT, SlowMarkerTool, TEST_LOGO, buffer_to_string, click_at,
    install_png_clipboard, line_index_of, mock_clipboard, mouse_move, no_user_shell, offline_zen,
    png_bytes, push_background_command, queued_peer, register_subagent_with_tool, screen_row_of,
    subagent_entry, user_entries, without_bar,
};
use mock_hub::{
    TestHub, connect_to_test_hub, pump_until_hub_ack, save_hub_test_session, wait_hub_event,
};
use mock_server::{MOCK_CONTEXT_WINDOW, MockReply, MockServer};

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
