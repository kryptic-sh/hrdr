//! End-to-end TUI tests.
//!
//! These drive a real [`App`] against a **mock OpenAI-compatible server** — no
//! network, no live model — through the same seams the event loop uses
//! (`on_key` for input, `on_turn_msg` for streamed agent events), then render to
//! a ratatui [`TestBackend`] and assert on the visible buffer. It's a child
//! module of `app`, so it reaches `App`'s private methods and fields directly.

use std::cell::RefCell;
use std::marker::PhantomData;
use std::sync::{
    Arc,
    RwLock,
    RwLockReadGuard,
    RwLockWriteGuard,
};

use crossterm::event::{
    KeyCode,
    KeyEvent,
    KeyModifiers,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Position;
use ratatui::style::Color;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use super::{
    Action,
    App,
    Entry,
    EntryKind,
    LoginModal,
    StatusBarMode,
    TurnMsg,
};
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
mod contrast;
mod diff_popup;
mod display;
mod file_watch;
mod goal;
mod harness;
mod header;
mod hub;
mod idle_nudge;
mod jail;
mod jail_resume;
mod keys;
mod late_ends;
mod messaging;
mod mock_hub;
mod mock_server;
mod models;
mod mouse;
mod notices;
mod panels;
mod persistence;
mod popups;
mod queue;
mod quota;
mod rebirth;
mod refused_default;
mod reload;
mod resume;
mod resume_busy;
mod screenshots;
mod scroll;
mod seam;
mod startup;
mod statusline;
mod title;
mod todo_panel;
mod tool_groups;
mod transcript;
mod turn_retry;
mod turns;
mod usage;
mod user_shell;

use harness::{
    Harness,
    OFFLINE_ENDPOINT,
    SlowMarkerTool,
    TEST_LOGO,
    buffer_to_string,
    click_at,
    install_png_clipboard,
    line_index_of,
    mock_clipboard,
    mouse_move,
    no_user_shell,
    offline_zen,
    png_bytes,
    push_background_command,
    queued_peer,
    register_subagent_with_tool,
    screen_row_of,
    subagent_entry,
    user_entries,
    wheel_at,
    without_bar,
};
// The test constructors in `app::startup` are outside this module's tree.
pub(crate) use harness::test_clipboard;
use mock_hub::{
    TestHub,
    connect_to_test_hub,
    pump_until_hub_ack,
    save_hub_test_session,
    uploads_through_turn_end,
    wait_hub_event,
};
use mock_server::{
    GatedMcpServer,
    HeldEndpoint,
    MOCK_CONTEXT_WINDOW,
    MockReply,
    MockServer,
};

/// The process-wide lock over `XDG_DATA_HOME` / `XDG_CONFIG_HOME`.
///
/// `isolated_data_home` holds it exclusively while its private root is
/// installed; every [`Harness`] and every session-saving `App` built without one
/// holds it shared for its lifetime, so the roots stay put under a live
/// harness. It keeps out other writers of the vars and the guarded apps — not
/// an unguarded app that still reads them.
///
/// Known limit: saves are detached tasks (`tokio::spawn` in `app/session.rs`)
/// that resolve the root when they run, so one still in flight when its harness
/// drops can write under a sibling's private root. That is why the directory is
/// deferred and why a test asserts on its own cwd's folder only.
static ENV_LOCK: RwLock<()> = RwLock::new(());

/// The one lock order between [`ENV_LOCK`] and [`crate::color_gate::lock`]:
/// data home first, colour gate second. Taking the data-home lock while this
/// thread already holds the colour gate is the inversion that deadlocked two
/// tests in plain `cargo test`, so it panics here instead of waiting forever.
const DATA_HOME_BEFORE_COLOR_GATE: &str = "lock order: take the data-home lock (Harness::new, \
     shared_data_home or isolated_data_home) before color_gate::lock(), never while holding the \
     colour gate; build the Harness or take the data-home guard first";

fn assert_color_gate_not_held() {
    assert!(
        !crate::color_gate::held(),
        "{}",
        DATA_HOME_BEFORE_COLOR_GATE
    );
}

#[derive(Default)]
struct ThreadRootHold {
    /// Shared holds taken on this thread; the read guard is taken for the first only.
    shared: usize,
    /// The read guard backing `shared > 0`; `None` while this thread's exclusive
    /// guard holds the write side.
    read_guard: Option<RwLockReadGuard<'static, ()>>,
    /// Whether this thread's `isolated_data_home()` guard holds the write lock.
    exclusive: bool,
}

thread_local! {
    static THREAD_ROOT_HOLD: RefCell<ThreadRootHold> =
        RefCell::new(ThreadRootHold::default());
}

fn acquire_shared_root() {
    THREAD_ROOT_HOLD.with(|hold| {
        let mut hold = hold.borrow_mut();
        if hold.exclusive {
            // This thread's own exclusive guard already pins the roots; taking a
            // read lock here would wait on the write lock this same thread holds.
            hold.shared += 1;
            return;
        }
        if hold.shared == 0 {
            assert_color_gate_not_held();
            // A previous test's panic must not poison the lock for everyone else.
            hold.read_guard = Some(ENV_LOCK.read().unwrap_or_else(|e| e.into_inner()));
        }
        // Shared holds nest: a second `Harness` on this thread (or a second
        // harness alongside the first) must not take a recursive read lock, which
        // std's `RwLock` may deadlock while a writer waits.
        hold.shared += 1;
    });
}

fn release_shared_root() {
    THREAD_ROOT_HOLD.with(|hold| {
        let mut hold = hold.borrow_mut();
        hold.shared -= 1;
        if hold.shared == 0 {
            hold.read_guard = None;
        }
    });
}

/// Holds [`ENV_LOCK`] shared for the lifetime of an `App` that saves sessions
/// without a [`Harness`]; dropped on the thread that took it.
pub(super) struct SharedDataHomeGuard {
    _not_send: PhantomData<*const ()>,
}

impl Drop for SharedDataHomeGuard {
    fn drop(&mut self) {
        release_shared_root();
    }
}

/// Take the shared side of [`ENV_LOCK`] for a test driving a session-saving
/// `App` without a [`Harness`].
pub(super) fn shared_data_home() -> SharedDataHomeGuard {
    acquire_shared_root();
    SharedDataHomeGuard {
        _not_send: PhantomData,
    }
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
/// Holds [`ENV_LOCK`] exclusively for its lifetime (see there for what it seals
/// and does not); restores `XDG_DATA_HOME` / `XDG_CONFIG_HOME` on drop.
///
/// Panics instead of hanging when this thread already holds the shared side (a
/// [`Harness`] or [shared guard](shared_data_home) is alive here), when a
/// second `isolated_data_home()` is taken on one thread, or when this thread
/// holds the colour gate (see [`DATA_HOME_BEFORE_COLOR_GATE`]).
pub(super) fn isolated_data_home() -> DataHomeGuard {
    let tmp = hrdr_test_support::tempdir();
    let lock = THREAD_ROOT_HOLD.with(|hold| {
        let mut hold = hold.borrow_mut();
        assert!(
            hold.shared == 0,
            "isolated_data_home() called while a Harness or shared data-home guard is \
             alive on this thread; build the Harness after it, or drop the Harness first"
        );
        assert!(
            !hold.exclusive,
            "isolated_data_home() is already held on this thread"
        );
        assert_color_gate_not_held();
        // A previous test's panic must not poison the lock for everyone else.
        let guard = ENV_LOCK.write().unwrap_or_else(|e| e.into_inner());
        hold.exclusive = true;
        guard
    });
    // SAFETY: the exclusive lock above is held until this guard's `_lock` field
    // drops, so no other test writes these vars and every guarded app holds it
    // shared; an unguarded app may still read them.
    unsafe { std::env::set_var("XDG_DATA_HOME", tmp.path()) };
    unsafe { std::env::set_var("XDG_CONFIG_HOME", tmp.path()) };
    DataHomeGuard {
        _lock: lock,
        tmp: Some(tmp),
    }
}

/// The lifetime of a private data home: holds the env lock and the temp dir, and puts
/// the process-wide roots back when the test ends.
pub(super) struct DataHomeGuard {
    _lock: RwLockWriteGuard<'static, ()>,
    tmp: Option<tempfile::TempDir>,
}

impl Drop for DataHomeGuard {
    fn drop(&mut self) {
        let (data, config, _cache) = hrdr_test_support::user_state_dirs();
        // SAFETY: the write lock is still held (it is dropped with this guard's
        // `_lock` field after this method returns), so no other test is writing
        // these vars.
        unsafe {
            std::env::set_var("XDG_DATA_HOME", data);
            std::env::set_var("XDG_CONFIG_HOME", config);
        }
        // Left on disk rather than deleted: see [`ENV_LOCK`]'s known limit.
        // `defer_tempdir`'s exit dtor still removes it at process exit rather
        // than accumulating one directory per run in tmpfs.
        if let Some(tmp) = self.tmp.take() {
            hrdr_test_support::defer_tempdir(tmp);
        }
        THREAD_ROOT_HOLD.with(|hold| {
            let mut hold = hold.borrow_mut();
            hold.exclusive = false;
            if !std::thread::panicking() {
                assert!(
                    hold.shared == 0,
                    "isolated_data_home() guard dropped while a Harness or shared \
                     data-home guard is still alive on this thread"
                );
            }
        });
    }
}
