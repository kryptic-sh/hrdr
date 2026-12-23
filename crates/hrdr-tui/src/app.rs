//! App state, the async event loop, and agent orchestration.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use hjkl_clipboard::Clipboard;
use hjkl_holler::HollerBus;
use hrdr_agent::{Agent, AgentConfig, AgentEvent, Todo};
use hrdr_editor::{PlainEngine, TuiEditorEngine, VimEngine};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Rows scrolled per mouse-wheel notch.
const MOUSE_SCROLL_LINES: usize = 3;

/// How long a `!command` may run: a day, which is to say "until the user stops
/// it".
///
/// The model's tools take `DEFAULT_TOOL_TIMEOUT_SECS` because a stuck tool call
/// hangs a turn. This is the user's own shell — the one thing in the app that
/// answers to nobody — so the only bound here is the one that stops a forgotten
/// process outliving the session.
const USER_SHELL_TIMEOUT_SECS: u64 = 60 * 60 * 24;

/// The most characters a single paste may insert — editor buffer or login key
/// field. A poisoned clipboard (a web page can set it) must not grow the buffer
/// into a multi-MB re-wrap-per-frame cost, and a pasted API key is small by
/// construction, so the cap never binds a real paste.
const MAX_PASTE_CHARS: usize = 256 * 1024;

/// How often an unseen diagnostics batch may raise its toast. A build that
/// warns every frame would otherwise reset one toast for its whole duration.
pub(crate) const ERROR_TOAST_COOLDOWN: Duration = Duration::from_secs(30);

/// Why a tool call an interrupt killed never returned — the end its block
/// settles with (`AgentRegistry::end_open_tools`).
const INTERRUPTED_CALL_REASON: &str = "interrupted";

fn fresh_render_cache_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
        next.checked_add(1)
    })
    .expect("TUI render cache ID exhausted")
}

/// Modified time and byte length of the user config file from a single
/// `metadata` call, used by hot-reload change detection.
fn current_config_stamp() -> (Option<SystemTime>, Option<u64>) {
    let Some(meta) = hrdr_agent::config_file_path().and_then(|p| std::fs::metadata(p).ok()) else {
        return (None, None);
    };
    (meta.modified().ok(), Some(meta.len()))
}

use crate::theme::Theme;

pub(crate) mod ask;
mod commands;
mod completion;
use completion::CompletionKind;
mod hub;
mod messaging;
mod messaging_tools;
mod selector;
mod session;
mod session_name;
pub(crate) mod statusline;
mod title;
mod util;

pub(crate) use ask::AskModal;
pub(crate) use completion::Completions;
use hrdr_agent::display_dir_with_style;
use hrdr_app::{git_branch, is_known_command, is_quit_command};
pub(crate) use selector::{
    CommandSelector, EffortSelector, LoginProviderSelector, ModelSelector, Selector,
    SessionSelector, ThemeSelector, command_selector, effort_selector, login_provider_selector,
    model_selector, session_selector, theme_selector,
};
// Re-exported so the `tui` driver module (which owns the event loop + terminal)
// can reach these terminal-facing helpers.
pub(crate) use util::{draft_from_editor, run_editor};

/// A running user `!command`: the background-registry entry it registered, and
/// the command itself for the history note a cancel writes.
pub(crate) struct UserShell {
    /// Registry id of the detached run — the panel row, the wake notice, and
    /// what a cancel marks cancelled.
    bg_id: u64,
    /// The command as typed, for the model's history note on cancel.
    command: String,
}

/// What a model-turn cancellation did, for callers that report or discard the
/// queued messages instead of restoring them into the composer.
pub(crate) struct CancelOutcome {
    pub(crate) peer_count: usize,
    pub(crate) discarded: usize,
    /// Queued commands (`/compact`) dropped with the queue.
    pub(crate) dropped_commands: usize,
}

/// What cancelling a user `!command` actually did, so a remote `Cancel` can
/// report only what was stopped or discarded.
pub(crate) enum UserShellCancelOutcome {
    /// Nothing was running (or the result had already been delivered).
    Noop,
    /// A running command was stopped.
    Stopped,
    /// The command had finished on its own; its output was discarded.
    FinishedDiscarded,
}

/// Which kind of full-page notice popup is currently open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PopupKind {
    Notice,
    Usage,
    /// Interactive `/background` command list (opened by `/background`, `F3`,
    /// the status bar count, or `… N more`). Refreshes live on render and
    /// supports keyboard selection (`Up`/`Down`/`j`/`k`/`PgUp`/`PgDn`, `Enter`
    /// to open the selected command's live detail view, `Esc`/`Ctrl+C` to
    /// close).
    BackgroundList {
        /// Currently selected row index in the snapshotted list.
        selected: usize,
        /// `(id, owner)` for each row in display order from the last snapshot.
        items: Vec<(u64, Option<String>)>,
    },
    /// Live-refreshing `/background <id>` detail popup. Refreshes its text from
    /// the session's background-task registries on every render while keeping
    /// the user's scroll position clamped safely.
    BackgroundDetail {
        id: u64,
        owner: Option<String>,
        /// Whether this detail view was opened from `BackgroundList`, so `Esc`
        /// returns to the list rather than closing straight to the transcript.
        from_list: bool,
    },
}

/// A slash command's data output (`/status`, `/usage`, `/help`, …), shown as a
/// full page over the transcript rather than a floating box: Esc (or a click on
/// its `[X]`) dismisses it. Scrolls with Up/Down and PgUp/PgDn when the text is
/// taller than the page, clamped to the content.
pub(crate) struct NoticePopup {
    /// The command's output, as-is (the popup renders it as plain text).
    pub(crate) text: String,
    /// Scroll offset from the top, in rows.
    pub(crate) scroll: u16,
    /// Furthest `scroll` can go — the wrapped content height minus the page's
    /// height. Set by `draw_notice_popup`, which is the only place that knows
    /// the wrap width; zero until the first render.
    pub(crate) max_scroll: u16,
    /// One page: the page's body row count, for PgUp/PgDn.
    pub(crate) page: u16,
    /// Distinguishes interactive data pages like `/usage` (which support `r`
    /// to refresh and live in-place updates) from static notices.
    pub(crate) kind: PopupKind,
}

impl NoticePopup {
    pub(crate) fn new(text: String) -> Self {
        Self {
            text,
            scroll: 0,
            max_scroll: 0,
            page: 0,
            kind: PopupKind::Notice,
        }
    }

    pub(crate) fn usage(text: String) -> Self {
        Self {
            text,
            scroll: 0,
            max_scroll: 0,
            page: 0,
            kind: PopupKind::Usage,
        }
    }

    pub(crate) fn background_list(text: String, items: Vec<(u64, Option<String>)>) -> Self {
        Self {
            text,
            scroll: 0,
            max_scroll: 0,
            page: 0,
            kind: PopupKind::BackgroundList { selected: 0, items },
        }
    }

    pub(crate) fn background_detail(
        text: String,
        id: u64,
        owner: Option<String>,
        from_list: bool,
    ) -> Self {
        Self {
            text,
            scroll: 0,
            max_scroll: 0,
            page: 0,
            kind: PopupKind::BackgroundDetail {
                id,
                owner,
                from_list,
            },
        }
    }
}

/// The `/login` modal's two phases: pick a provider from a fuzzy list, then —
/// for a remote key-based provider — enter the API key in a masked field.
/// OAuth and keyless providers finish straight from the first phase.
pub(crate) enum LoginModal {
    Providers(LoginProviderSelector),
    Key {
        /// Provider name the key belongs to.
        name: String,
        /// Friendly label for the modal title.
        label: String,
        /// The plaintext-storage warning shown above the field.
        warning: String,
        /// The key as typed/pasted (rendered masked).
        input: String,
    },
    /// A browser OAuth login is in flight. Esc / `/cancel` abandons it (a late
    /// result is ignored by `login_id` mismatch); `Switching` cannot be
    /// interrupted.
    Authorizing {
        /// Rejects a stale/duplicate login's late [`TurnMsg::BrowserLogin`].
        login_id: u64,
        /// The provider being authorized (`chatgpt` / `openrouter`).
        provider: String,
        /// Friendly label for the modal title.
        label: String,
    },
    /// The credential is saved and the live provider switch is running — the
    /// final transaction, deliberately NOT cancellable.
    Switching {
        label: String,
    },
}

// The display-mode enums live in the shared `hrdr-app` core so every frontend
// resolve/persist these settings identically.
pub(crate) use hrdr_app::StatusBarMode;
pub(crate) use hrdr_app::StatusBarRenderer;

/// What a key press asks the driver to do (for actions needing the terminal).
/// Returned by [`App::on_key`] so the render/terminal layer stays outside `App`.
pub(crate) enum Action {
    None,
    OpenEditor,
    /// Open a specific file in `$EDITOR` (from `/edit <file>`).
    OpenFile(std::path::PathBuf),
    /// Force a full clear + repaint (Ctrl+L), to fix terminal corruption.
    Redraw,
    /// Send what is typed and deliver the focused pane's queued messages now
    /// (Ctrl+Enter). Async — see [`App::interrupt_and_flush`] — so the driver
    /// performs it rather than the key handler.
    Flush,
}

/// A render-agnostic clickable rectangle (screen cells), for mouse hit-testing
/// without depending on the renderer's geometry types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HitRect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl From<ratatui::layout::Rect> for HitRect {
    fn from(r: ratatui::layout::Rect) -> Self {
        Self {
            x: r.x,
            y: r.y,
            w: r.width,
            h: r.height,
        }
    }
}

impl HitRect {
    /// Whether the cell at `(col, row)` is inside this rectangle.
    pub fn contains(&self, col: u16, row: u16) -> bool {
        col >= self.x && col < self.x + self.w && row >= self.y && row < self.y + self.h
    }

    /// `(col, row)` pulled inside this rectangle — a drag that leaves the
    /// transcript still selects up to its edge.
    pub fn clamp(&self, col: u16, row: u16) -> (u16, u16) {
        (
            col.clamp(self.x, (self.x + self.w).saturating_sub(1)),
            row.clamp(self.y, (self.y + self.h).saturating_sub(1)),
        )
    }
}

/// An ordered selection: its `(start, end)` screen cells, top-left first.
pub(crate) type SelectionSpan = ((u16, u16), (u16, u16));

/// A mouse drag across the transcript, in screen cells. The text under it is
/// harvested from the rendered frame — what is on screen is what is copied — so
/// the selection is held as screen coordinates, not transcript offsets, and dies
/// the moment the frame beneath it can no longer be trusted (a key, a scroll).
#[derive(Clone, Copy)]
pub(crate) struct MouseSelection {
    /// Where the button went down, and where the pointer is now. Either may be
    /// the earlier of the two on screen — [`App::selection_span`] orders them.
    anchor: (u16, u16),
    head: (u16, u16),
    /// The pane the drag started in: its rect decides where the head clamps and
    /// which horizontal band [`paint_selection`](crate::ui::paint_selection)
    /// reads interior rows over.
    area: SelectionArea,
    /// The button is still down: the head still follows the pointer.
    dragging: bool,
    /// The pointer left the anchor cell, which is what tells a selection from a
    /// plain click (the click the transcript's blocks answer to).
    moved: bool,
}

impl MouseSelection {
    /// The pane this selection is anchored in.
    pub(crate) fn area(&self) -> SelectionArea {
        self.area
    }
}

/// Which pane a mouse selection is anchored in. Select-to-copy works over the
/// transcript, the input pane and the status bar alike; each area's rect bounds
/// the drag and is the band its copied rows are read over.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SelectionArea {
    Transcript,
    Input,
    Status,
}

// The transcript item model + its representation-independent queries
// (search/count/export) live in the shared `hrdr-app` core.
use hrdr_agent::EntryId;
pub(crate) use hrdr_app::{Entry, EntryKind};

/// Whether a hub-originated disconnect has been requested and whether its
/// acknowledgement flush has already been scheduled for that connection.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum HubDisconnectState {
    Requested(u64),
    Flushing(u64),
}

/// Messages from the background agent task back to the UI loop.
pub(crate) enum TurnMsg {
    Event(AgentEvent),
    /// An event emitted by model-switch compaction outside a turn, bound to the
    /// pane whose agent incurred it.
    SwitchEvent(hrdr_app::PaneId, AgentEvent),
    /// Switch preparation finished after releasing the pane's agent mutex.
    /// Carries the token the switch was given when it started (see
    /// [`App::switch_tokens`]), so a completion names the switch it ends.
    SwitchComplete(hrdr_app::PaneId, u64, hrdr_app::SwitchCompletion),
    /// Turn finished; `Some` carries an error string.
    Done(Option<String>),
    /// An `ask` tool call pushed a request into [`App::pending_asks`]; this
    /// unit wake tells the UI loop to install the question modal.
    Ask,
    /// Session messaging started, publishing this registration; `true` when it
    /// is published under the provisional id of a session with none yet.
    MessagingStarted(
        messaging::Published,
        bool,
        Result<Arc<hrdr_agent::messaging::Messaging>, String>,
    ),
    /// This runtime's registration was republished (provisional flag as above).
    MessagingRefreshed(
        Arc<hrdr_agent::messaging::Messaging>,
        messaging::Published,
        bool,
        Result<(), String>,
    ),
    /// A peer message arrived; the loop iteration this wakes delivers it.
    PeerReady,
    /// A same-session sub-agent message reached the main mailbox; the loop
    /// iteration this wakes delivers it like `PeerReady`.
    MainMessageReady,
    /// A verified `Origin::User` command received from the remote-control hub.
    HubCommand(hrdr_agent::hub::VerifiedHubCommand),
    /// The hub command acknowledgement has been flushed; finish a deferred
    /// hub-originated `/remote-control off` if that connection is still current.
    HubDisconnect(u64),
    /// A failed messaging start is due a retry; the loop iteration this wakes
    /// makes it.
    MessagingRetry,
    /// An off-thread session save finished: `Ok(path)` once the snapshot is
    /// atomically on disk, or the error. Sent by the save task spawned by
    /// [`App::enqueue_save`]; `seq` tags the generation so a message drained
    /// after [`App::await_saves`] already consumed that save is ignored.
    SaveDone {
        seq: u64,
        result: Result<String, String>,
    },
    /// Out-of-band system line (e.g. async `/models` result).
    System(String),
    /// A slash command's data output (`/status`, `/usage`, `/help`, …) from a
    /// spawned line task — shown in an Esc-dismissible popup.
    Popup(String),
    /// Connected-provider usage, quota, and balance snapshots refreshed in the
    /// background for `/usage` and the per-focused-agent status bar.
    ProviderUsageRefreshed(Vec<hrdr_app::ProviderUsageSnapshot>),
    /// Out-of-band diff block (e.g. async `/diff` result).
    Diff(String),
    /// Compaction finished: `Ok((before, after))` message counts, or an error.
    /// Carries the pane whose agent was summarized — `/compact` acts on the
    /// conversation being viewed, so its clock and its stale context reading are
    /// that agent's, not the session's.
    Compacted(
        hrdr_app::PaneId,
        Result<hrdr_agent::CompactionReport, String>,
    ),
    /// The idle cache-expiry check finished. `Some` when it actually compacted;
    /// `None` when the agent decided it was not due after all.
    CacheExpiryCompacted(Option<hrdr_agent::CompactionReport>),
    /// The endpoint's advertised context window, probed on a background task.
    /// Carries the pane whose agent was probed and the model it was on when it was
    /// asked: the answer describes that model only, so it is dropped if the agent
    /// has moved to another one (a startup auto-resume swapping a saved session
    /// in) by the time it lands.
    ContextWindow(hrdr_app::PaneId, hrdr_agent::ModelRef, u32),
    /// A `/model` switch was ACCEPTED by the agent: adopt the identity it actually
    /// took — and the endpoint/window that moved with it — onto that pane's chrome.
    /// Sent by the switch task, never by the keystroke: settling a switch can need a
    /// network round-trip (confirming a ChatGPT entitlement), and a switch that is
    /// then refused must leave the status bar where the agent stayed.
    Identity(
        hrdr_app::PaneId,
        hrdr_agent::ModelRef,
        Option<String>,
        Option<u32>,
        Option<hrdr_agent::CompactionReport>,
    ),
    /// A browser OAuth login's exchange/save step finished. Carries the typed
    /// outcome (with its originating `login_id`) so the loop can reject a stale
    /// login and, on a match, run the live provider switch.
    BrowserLogin(hrdr_app::BrowserLoginOutcome),
    /// An async ChatGPT catalog load finished. Carries the generation it was
    /// spawned at (a stale generation is dropped), the entitled rows, the source,
    /// and an optional warning.
    ModelCatalog {
        generation: u64,
        models: Vec<hrdr_agent::ChatGptModel>,
        source: hrdr_agent::CatalogSource,
        warning: Option<String>,
    },
    /// An async ACP model probe finished for one or more ACP providers.
    /// Successful/completed probes populate the session cache even if the
    /// picker closed in the meantime; the open picker is updated only when
    /// `generation` still matches.
    AcpModelCatalog {
        generation: u64,
        discovered: Vec<(
            hrdr_agent::acp::AcpServerSpec,
            Vec<hrdr_agent::acp::AcpModelInfo>,
        )>,
    },
    /// A background provider model-list refresh finished (stale caches on
    /// `/model` open, or a forced refresh after login/key replacement). The open
    /// picker rebuilds its rows from the updated caches.
    ProviderModelsRefreshed,
    /// `@file` completion index built off-thread for `cwd` — each entry is
    /// `(path, lowercase_path)`, the lowercase half precomputed by the builder.
    FileIndex(std::path::PathBuf, Vec<(String, String)>),
    /// The watched cwd changed on disk (pathless event or watcher error).
    /// The `@file` index is stale; the frontend invalidates it.
    FileIndexDirty,
    /// Filtered per-path filesystem events from the recursive cwd watcher
    /// (entries under `WALK_SKIP_DIRS` already excluded). Invalidates the
    /// `@file` index and drives watched-file transcript notices and diffs
    /// during active turns.
    FileWatchEvents(Vec<std::path::PathBuf>),
    /// A background [`notify::RecommendedWatcher`] finished recursive
    /// registration for the cwd at `generation`; ignored if a newer
    /// [`App::arm_file_watcher`] call has since superseded it.
    FileWatcherReady {
        generation: u64,
        watcher: Box<notify::RecommendedWatcher>,
    },
    /// Startup MCP server connection finished; each string is a human-readable
    /// status line from [`hrdr_agent::Agent::connect_mcp`].
    McpConnected(Vec<String>),
    /// Background command and skill discovery finished for `generation`;
    /// ignored if a newer discovery, `/cwd`, or `/reload` has superseded it.
    ExtensionsDiscovered {
        generation: u64,
        commands: Vec<hrdr_app::Command>,
        skills: hrdr_app::DiscoveredSkills,
    },
    /// Background startup `auto_resume` lookup finished for `generation`;
    /// ignored if a newer generation, active turn, or non-empty session has
    /// superseded it. Boxed payload keeps `TurnMsg` compact while avoiding a
    /// heap allocation when `None`.
    AutoResumeLoaded {
        generation: u64,
        loaded: Option<Box<hrdr_app::TailFirstSessionOpen>>,
    },
    /// Background prefix backfill for a tail-first resumed session; ignored if
    /// a newer session/resume generation has superseded it or the active
    /// session id no longer matches.
    TranscriptBackfill {
        generation: u64,
        session_id: String,
        older_entries: Vec<hrdr_agent::Entry>,
    },
    /// The config file changed on disk (from the shared watcher).
    ConfigChanged,
    /// A status-line command run finished, under the generation it started with:
    /// `Ok` is its parsed ANSI line, `Err` why there is none (it would not start,
    /// failed, said nothing, flooded stdout, or timed out). A failure keeps the
    /// previous line on screen.
    StatusLine(u64, Result<Vec<ratatui::text::Span<'static>>, String>),
}

/// Capacity of the UI event channel ([`App::tx`] → the render loop).
///
/// The render loop drains the *entire* channel on every wake (a `recv` then a
/// `try_recv` loop, see `tui::run_loop`), so in steady state it sits near
/// empty. A bound is still needed for the window where the consumer is *not*
/// draining — a slow `terminal.draw`, or the seconds/minutes the loop is
/// suspended inside `$EDITOR` — while a fast local model streams tokens. The
/// old unbounded channel let that window queue without limit. The cap leaves
/// generous headroom for the control events (tool start/end, notices, usage)
/// that accrue during such a stall — the token deltas themselves are coalesced
/// by [`EventSender`] into O(1) messages — while capping worst-case memory.
/// Mirrors the agent's own `UI_STREAM_CAP` house value.
const TUI_EVENT_CAP: usize = 1024;

/// Coalescing, bounded sink for a turn's [`AgentEvent`] stream.
///
/// The agent turn drives events through a **synchronous** `FnMut` callback, so
/// it cannot `await` backpressure inline. Feeding a fast token stream straight
/// into a bounded channel with `try_send` would force a choice between blocking
/// (impossible here) and dropping — and dropping a `ToolEnd`/error/state event
/// is not acceptable. This sink resolves that by keeping a FIFO backlog outside
/// the channel and draining it opportunistically:
///
/// * Adjacent streaming deltas of the same kind (`Text`, `Reasoning`, or
///   `ToolOutput` for one call id) **coalesce** into the backlog's tail message
///   before they ever reach the channel. This is exactly what the consumer
///   would render anyway — every delta is a `push_str` (see
///   `hrdr_app::apply_event`) — so it holds the token stream at O(1) queued
///   messages regardless of arrival rate.
/// * Every other event is **never dropped or merged**: it waits in the backlog,
///   in order, until the channel accepts it.
///
/// [`EventSender::drain`] flushes any backlog still outstanding when a turn ends
/// during a stall, applying real (async) backpressure at the turn boundary. A
/// closed receiver (the app shutting down) turns every send into a no-op error
/// rather than a block, so a producer awaiting capacity can never deadlock.
/// The on-disk position of the session's round journal: the `.json` holds the
/// first `base` messages (anchored by `base_anchor`), and the journal carries
/// them up to `written` (anchored by `written_anchor`). A mid-turn save whose
/// history extends exactly `written` appends only the new tail.
#[derive(Clone)]
pub(crate) struct RoundCursor {
    id: String,
    base: usize,
    base_anchor: String,
    written: usize,
    written_anchor: String,
}

impl RoundCursor {
    /// The cursor once a full save has written `messages` for session `id`: the
    /// `.json` holds them all and no journal is open yet.
    pub(crate) fn after_full_save(id: &str, messages: &[hrdr_agent::Message]) -> Self {
        let anchor = hrdr_agent::journal_anchor(messages);
        Self {
            id: id.to_string(),
            base: messages.len(),
            base_anchor: anchor.clone(),
            written: messages.len(),
            written_anchor: anchor,
        }
    }
}

struct EventSender {
    tx: mpsc::Sender<TurnMsg>,
    backlog: std::collections::VecDeque<TurnMsg>,
}

impl EventSender {
    fn new(tx: mpsc::Sender<TurnMsg>) -> Self {
        Self {
            tx,
            backlog: std::collections::VecDeque::new(),
        }
    }

    /// Enqueue one event — coalescing streaming deltas into the backlog tail —
    /// then push as much of the backlog into the channel as it will accept.
    fn send(&mut self, ev: AgentEvent) {
        if !self.coalesce_into_tail(&ev) {
            self.backlog.push_back(TurnMsg::Event(ev));
        }
        self.pump();
    }

    /// If `ev` is a streaming delta whose kind (and, for tool output, call id)
    /// matches the current backlog tail, append its text there and report
    /// `true`. Only the tail is eligible: any earlier message may have an
    /// order-sensitive event queued behind it.
    fn coalesce_into_tail(&mut self, ev: &AgentEvent) -> bool {
        let Some(TurnMsg::Event(tail)) = self.backlog.back_mut() else {
            return false;
        };
        match (tail, ev) {
            (AgentEvent::Text(acc), AgentEvent::Text(delta)) => {
                acc.push_str(delta);
                true
            }
            (AgentEvent::Reasoning(acc), AgentEvent::Reasoning(delta)) => {
                acc.push_str(delta);
                true
            }
            (
                AgentEvent::ToolOutput {
                    id: acc_id,
                    chunk: acc,
                },
                AgentEvent::ToolOutput {
                    id: delta_id,
                    chunk: delta,
                },
            ) if *acc_id == *delta_id => {
                acc.push_str(delta);
                true
            }
            _ => false,
        }
    }

    /// Push backlog messages into the channel until it is full or the backlog is
    /// empty. Non-blocking: a full channel leaves the remainder queued for the
    /// next call; a closed channel discards it (the receiver is gone).
    fn pump(&mut self) {
        while let Some(msg) = self.backlog.pop_front() {
            if let Err(e) = self.tx.try_send(msg) {
                match e {
                    mpsc::error::TrySendError::Full(msg) => {
                        self.backlog.push_front(msg);
                        break;
                    }
                    mpsc::error::TrySendError::Closed(_) => {
                        self.backlog.clear();
                        break;
                    }
                }
            }
        }
    }

    /// Flush any remaining backlog, awaiting channel capacity. Called once a turn
    /// ends: if the stall that backed the queue up outlived the turn, this is
    /// where the tail events finally land. A closed receiver ends the drain at
    /// once instead of blocking.
    #[cfg(test)]
    async fn drain(mut self) {
        while let Some(msg) = self.backlog.pop_front() {
            if self.tx.send(msg).await.is_err() {
                break;
            }
        }
    }

    /// Take everything still queued, so a caller can await those sends without
    /// holding the lock this sink is shared behind — the turn's event hook and its
    /// completion hook are separate closures over the same sink.
    fn take_backlog(&mut self) -> Vec<TurnMsg> {
        self.backlog.drain(..).collect()
    }
}

/// One draft put aside with Ctrl+S: the message being written, whole.
///
/// The text alone was not the draft — a pasted image sits beside it on the
/// composer and is just as much part of the message — so stashing only the text
/// left the image behind for whatever draft was popped next, reuniting words and
/// a picture that were never typed together.
pub(crate) struct StashedDraft {
    text: String,
    attachments: Vec<hrdr_tools::Attachment>,
}

pub(crate) struct App {
    agent: Arc<tokio::sync::Mutex<Agent>>,
    /// Every agent this session can show: the main one, plus each retained
    /// sub-agent. The main agent's transcript lives in its pane — `state`'s copy
    /// is a serialization shape, refreshed from the pane at save time.
    pub(crate) panes: hrdr_app::PaneSet,
    /// Whether `panes` has been synced from the registry at least once. Until
    /// then [`Self::session_jailed`] and [`Self::active_pane_jailed`] fall back
    /// to the config's effective mode; after it they follow the panes, so a
    /// config reload cannot change a running agent's jail.
    panes_synced: bool,
    /// The agent's live sub-agent registry — the source the pane list is
    /// reconciled against, and where a pane's steering queue and `Agent` come from.
    pub(crate) registry: hrdr_agent::AgentRegistry,
    /// Durable `(transcript_dir, transcript_stem)` of the active sub-agent pane
    /// last seen live in the registry. Used by [`Self::sync_panes`] to fall back
    /// to the restored-row path when the viewed sub-agent is released while open.
    active_subagent_identity: Option<(u64, std::path::PathBuf, String)>,
    /// Shared cell for the sub-agent transcript dir, handed to the agent config
    /// and refreshed whenever the session id is assigned (see
    /// [`Self::refresh_subagent_dir`]).
    subagent_dir: Arc<std::sync::Mutex<Option<std::path::PathBuf>>>,
    /// The name policy the `rename_session` tool reads, and the rename it asked
    /// for that the next turn save applies. Updated by `/rename`, a resume and
    /// `/clear` (see `session_name`).
    session_name: session_name::SharedSessionName,
    /// A session was created by [`Self::reserve_session_id`] at turn start, so
    /// the first autosave still owes the user the "session saved" notice. The
    /// reservation stays silent on purpose: announcing it there would print the
    /// notice ahead of the reply rather than after the turn, where it belongs.
    session_notice_pending: bool,
    /// Last autosave error shown in the transcript. Identical failures stay
    /// silent until a save succeeds, preventing every checkpoint from spamming.
    session_save_error: Option<String>,
    /// The coalescer's waiting snapshot: a save is in flight, and this newer
    /// state is what the next save task writes (latest-wins — a later save
    /// always supersedes an in-flight one). Captured on the UI thread at
    /// enqueue time, so a `/rename` or `/clear` after that point cannot
    /// interleave with a stale write. `Some` implies [`Self::save_in_flight`].
    pending_save: Option<hrdr_app::SessionState>,
    /// Whether any save folded into `pending_save` needed the full `.json`
    /// rather than a round-journal append (see [`RoundCursor`]).
    pending_full: bool,
    /// What the session's files on disk hold, for deciding whether a mid-turn
    /// save can append the round to the journal instead of rewriting the
    /// `.json`. `None` → the next save is a full one.
    round_cursor: Option<RoundCursor>,
    /// Whether a session-save task is currently writing (serialize + atomic
    /// fs write, both off the UI thread).
    save_in_flight: bool,
    /// Monotonic counter incremented for each spawned save task, paired with
    /// [`TurnMsg::SaveDone::seq`] so a `SaveDone` drained after
    /// [`Self::await_saves`] already consumed that save is ignored.
    save_gen: u64,
    /// Per-task result channel for the currently in-flight save, awaited by
    /// [`Self::await_saves`]. Unlike a `Notify`, each spawned save gets its own
    /// oneshot so an earlier completion can never leave a stale permit behind,
    /// and the caller observes whether the write actually succeeded.
    save_done_rx: Option<tokio::sync::oneshot::Receiver<Result<String, String>>>,
    /// Session-save failures observed during [`Self::save_on_graceful_exit`],
    /// printed to stderr once the terminal leaves the alt screen.
    pub(crate) exit_save_errors: Vec<String>,
    /// The open-lock for the session currently loaded, if any. Held for the whole
    /// time this session is active so a second hrdr instance can't resume the same
    /// session and silently clobber our turns (last-writer-wins). Set when a
    /// session is minted (first save), resumed (picker / `/resume`), or
    /// auto-resumed; dropped — releasing the lock — on `/new` and on exit.
    active_lock: Option<hrdr_app::SessionLock>,
    /// The id-reservation of a session minted by [`Self::reserve_session_id`]
    /// whose first write has not landed yet. Held here (not in the save task)
    /// so a `/clear`/`/resume` that discards the pending write drops it too —
    /// its drop removes the `.id.lock` a failed first write would otherwise
    /// leave behind. Taken into the save task by [`Self::enqueue_save`].
    pending_reservation: Option<hrdr_agent::Reservation>,
    pub(crate) editor: Box<dyn TuiEditorEngine>,
    /// Resolved chat-UI colors (from an hjkl theme).
    pub(crate) theme: Theme,
    /// ASCII art the session header animates, owned by the caller of
    /// [`crate::run`] — the TUI embeds no logo of its own.
    pub(crate) logo: &'static str,
    /// Persistent clock anchor for the header's logo animation. Captured once:
    /// re-anchoring per frame would pin the animation's tick at 0.
    pub(crate) header_anchor: Instant,
    /// Whether the last draw's transcript viewport contained logo glyphs,
    /// regardless of overlays painted above them.
    pub(crate) logo_visible: bool,
    /// Status-bar mode: none / truncate / wrap (`/statusbar`).
    pub(crate) statusbar_mode: StatusBarMode,
    /// Which renderer draws the row when no `statusline_command` is set:
    /// hudr's embedded bar (the default) or the built-in sections.
    pub(crate) statusbar_renderer: StatusBarRenderer,
    /// hrdr's `[hudr]` table, layered over hudr's own config file by hudr.
    pub(crate) hudr_overrides: Option<toml::Value>,
    /// The embedded hudr bar's current render, cached by the payload, width and
    /// override table it was drawn from.
    pub(crate) hudr_bar: statusline::HudrBar,
    /// The custom status-line command (`statusline_command`): its last good
    /// line, the run in flight, and any failure beside it. Idle — and the native
    /// bar is what renders — when no command is configured.
    pub(crate) status_line: statusline::StatusLine,
    /// Width of the last drawn status row's *content* — the bar's inner width,
    /// not the terminal's, since that is the room a renderer actually has —
    /// reported to the status-line command so it renders for the terminal that is
    /// actually there.
    pub(crate) terminal_width: u16,
    /// The input discipline, so the payload reports a vim mode only for an
    /// editor that has one (the plain engine has no modes).
    pub(crate) vim_mode: bool,
    // ---- status bar info ----
    /// Working directory, home-shortened for display.
    pub(crate) dir: String,
    /// Raw cwd backing the chrome, available while a turn holds the agent lock.
    dir_cwd: std::path::PathBuf,
    /// Current git branch, if the cwd is in a repo.
    pub(crate) branch: Option<String>,
    /// Icon set for the TUI chrome (status bar glyphs).
    pub(crate) icon_mode: hjkl_icons::IconMode,
    /// Glyph set the frame is drawn with, resolved from `glyph_mode` (and the
    /// terminal it detected) at the last load.
    pub(crate) glyphs: hrdr_app::Glyphs,
    /// Colour depth the frame is drawn with, resolved from `color` (and the
    /// terminal it detected) at the last load.
    pub(crate) color_depth: hrdr_app::ColorDepth,
    /// Set when the resolved glyph set or colour depth changes mid-session: the
    /// driver clears the screen before the next frame rather than letting
    /// ratatui's diff keep the previous frame's substitutions.
    pub(crate) repaint: bool,
    /// Config kept for mid-session provider resolution (the `/model` picker).
    cfg: AgentConfig,
    /// CLI values that outrank a config reload — see [`hrdr_app::LaunchOverrides`].
    launch_overrides: hrdr_app::LaunchOverrides,
    /// Whether the user explicitly passed `--model` on the CLI. When `true`,
    /// startup `auto_resume` keeps the CLI-specified model instead of adopting
    /// the resumed session's saved model; manual `/resume` still adopts it.
    explicit_model: bool,
    /// Whether slow startup I/O (extension discovery, recursive file-watcher
    /// registration) is deferred off the UI thread. Enabled in production
    /// (`hrdr_tui::run`) and disabled in unit/e2e harnesses unless a test opts
    /// in, so tests do not observe unexpected background messages on `rx`.
    pub(crate) defer_startup_io: bool,
    /// Generation counter for background startup `auto_resume` loads; bumped
    /// whenever a newer startup resume is launched or superseded by user
    /// input, `/new`, `/resume`, fork, or `/cwd`.
    pub(crate) auto_resume_generation: u64,
    /// Generation counter for background tail-first transcript backfills;
    /// bumped whenever the main transcript is cleared/replaced or a new
    /// backfill is spawned, independent of `auto_resume_generation` so a
    /// follow-up prompt or `/cwd` after adoption does not drop an in-flight
    /// prefix backfill.
    pub(crate) transcript_backfill_generation: u64,
    /// True while a background startup `auto_resume` lookup is in flight.
    pub(crate) auto_resume_in_flight: bool,
    /// True when startup `auto_resume` was deferred by `defer_startup_io` and
    /// is waiting for [`Self::spawn_auto_resume`] to launch it.
    pub(crate) pending_auto_resume: bool,
    /// True when the startup checks ([`Self::spawn_startup_checks`]) are waiting
    /// for startup `auto_resume` to settle (and the identity switch of a session
    /// it adopted to land), so they run against the session it leaves in place
    /// rather than the launch config's.
    pub(crate) deferred_startup_checks: bool,
    /// The token of the identity switch a session adoption started, until that
    /// switch reports [`TurnMsg::SwitchComplete`]. The startup checks wait for
    /// it too: until it lands the agent is still on the launch identity.
    pub(crate) adoption_switch: Option<u64>,
    /// The last token handed to an identity switch: each switch's completion
    /// poster takes the next one, so a [`TurnMsg::SwitchComplete`] names the
    /// switch it ends even while another is in flight.
    switch_tokens: AtomicU64,
    /// Last-seen mtime of the config file, for hot-reload polling.
    config_mtime: Option<SystemTime>,
    /// Last-seen byte length of the config file, paired with `config_mtime` so
    /// a truncate-then-write within one coarse mtime tick still triggers reload.
    config_len: Option<u64>,
    /// OS clipboard for `/copy` (None if unavailable).
    clipboard: Option<Clipboard>,
    /// Images/PDFs the composer is holding for the message being written —
    /// clipboard pastes, which have no path for an `@mention` to name.
    ///
    /// **In memory, deliberately.** An [`hrdr_tools::Attachment`] holds its bytes
    /// behind an `Arc`, so this costs one screenshot of resident memory and
    /// nothing else; a temp file would need a lifetime policy of its own for
    /// every way a message can end (sent, cancelled with Ctrl+C, abandoned by
    /// quitting, lost to a crash), and would leave litter behind the first one
    /// that was missed. Dropping the vector *is* the cleanup. Persisting a
    /// pasted image across a resume needs somewhere durable and is its own
    /// slice; until then the bytes live exactly as long as the composer does.
    pub(crate) pending_attachments: Vec<hrdr_tools::Attachment>,
    /// Serial for naming pasted bytes (`pasted-1.png`), so two images pasted into
    /// one message — or one session — are told apart by the model and the reader.
    paste_seq: u64,
    /// Selected row in the completion popup (slash command or `@file`).
    pub(crate) completion_idx: usize,
    /// When true, `active_completions()` returns `None` so Up/Down keys
    /// fall through to history navigation instead of being intercepted
    /// by the completion popup. Set by history recall, cleared on typing.
    suppress_completions: bool,
    /// Submitted-input history + Up/Down browsing (from the shared core).
    pub(crate) history: hrdr_app::HistoryBrowser,
    /// Cached relative file paths under the cwd, for `@file` completion. Each
    /// entry is `(path, lowercase_path)` — the lowercase half is built once by
    /// `hrdr_app::spawn_file_index`, so ranking never re-lowercases the index.
    file_index: Vec<(String, String)>,
    /// The cwd `file_index` was built for; rebuilt when the cwd changes or a
    /// filesystem change lands in the watched tree.
    file_index_cwd: Option<std::path::PathBuf>,
    /// An off-thread index build is in flight (don't spawn another).
    file_index_building: bool,
    /// A filesystem change landed while a build was in flight, so the build
    /// result about to land is already stale. Keeps the cache invalidated
    /// until the next build starts (which clears it).
    file_index_dirty: bool,
    /// Recursive watcher on the cwd; its events (create/rename/remove —
    /// anything but a read) arrive as [`TurnMsg::FileIndexDirty`] and
    /// invalidate the `@file` index. `None` when no watcher could be
    /// established — completion then refreshes only on cwd changes.
    file_watcher: Option<notify::RecommendedWatcher>,
    /// Monotonic generation for async file-watcher setup. Bumped on every
    /// [`Self::arm_file_watcher`] call so a watcher finishing for an earlier
    /// directory is dropped instead of replacing the current one.
    file_watcher_generation: u64,
    /// Per-turn watched-file baseline, debounce, and diff tracker.
    file_watch: hrdr_app::FileWatchTracker,
    /// Show every tool result in full (`/verbose on`); per-entry expansion
    /// overrides this for individual tool groups. Reasoning blocks are
    /// controlled separately by [`Self::thinking`].
    pub(crate) verbose: bool,
    /// Show the model's reasoning blocks in full (`/thinking on`); per-entry
    /// [`Self::open_entries`] overrides this for individual thoughts when off.
    pub(crate) thinking: bool,
    /// A file `/edit` requested to open in `$EDITOR`, consumed by the run loop.
    pending_edit: Option<std::path::PathBuf>,
    /// The open `/model` selector modal; while `Some`, it captures every key.
    pub(crate) model_selector: Option<ModelSelector>,
    /// Authoritative monotonic generation for async model-catalog loads. Owned
    /// by `App` (not the selector) so it survives the picker's open/close: a
    /// catalog result is applied only when its captured snapshot still equals
    /// this. Bumped on every selector close/cancel and provider/session change.
    pub(crate) model_gen: u64,
    /// Whether an async ChatGPT catalog load is in flight for the open picker.
    pub(crate) model_loading: bool,
    /// Whether an async ACP model probe is in flight for the open picker.
    pub(crate) acp_model_loading: bool,
    /// Provenance of the rows currently shown (fresh / stale / built-in
    /// fallback), rendered separately from the startup guidance.
    pub(crate) model_source: Option<hrdr_agent::CatalogSource>,
    /// Entitled ChatGPT models loaded for the current picker session, retained
    /// so a concurrent ACP probe result does not clobber them (or vice versa).
    pub(crate) model_chatgpt: Vec<hrdr_agent::ChatGptModel>,
    /// Optional single-provider filter active on the open `/model` picker.
    pub(crate) model_filter_provider: Option<hrdr_agent::ProviderName>,
    /// Session-scoped in-memory cache of dynamically probed ACP models keyed by
    /// [`hrdr_agent::acp::AcpServerSpec`], so reopening `/model` is instant.
    pub(crate) acp_model_cache: std::collections::HashMap<
        hrdr_agent::acp::AcpServerSpec,
        Vec<hrdr_agent::acp::AcpModelInfo>,
    >,
    /// Cached connected-provider usage, quota, and balance snapshots, populated
    /// asynchronously when `/usage` (or `/cost`) refreshes.
    pub(crate) provider_usage: Vec<hrdr_app::ProviderUsageSnapshot>,
    /// The agents' copy of [`Self::provider_usage`], read by their
    /// `agent_usage` tool: the handle the main agent's config carries, kept here
    /// because a config reload replaces `cfg`.
    pub(crate) provider_usage_cache: hrdr_agent::ProviderUsageCache,
    /// Whether a background connected-provider usage refresh is currently in flight.
    pub(crate) provider_usage_loading: bool,
    /// A launch message held while the refused-default picker is open. Sending it
    /// first would put the turn on the identity the account just refused; it goes
    /// out when a model switch lands, or back to the input box on cancel.
    pub(crate) held_startup_input: Option<String>,
    /// The open `/resume` session picker modal; while `Some`, it captures every key.
    pub(crate) session_selector: Option<SessionSelector>,
    /// Memoized rendered rows for the open `/resume` picker, keyed by its
    /// filter + modal width — the picker repaints every frame and the rows only
    /// move when the filter does. Cleared when the picker (re)opens, so a fresh
    /// `list_sessions` is never hidden behind the previous open's rows.
    pub(crate) session_rows: Option<crate::ui::SessionRows>,
    /// The open `/theme` picker modal; while `Some`, it captures every key and
    /// live-previews the highlighted theme.
    pub(crate) theme_selector: Option<ThemeSelector>,
    /// The theme in force when the `/theme` picker opened — restored on Esc
    /// (and while no row matches its filter).
    pub(crate) theme_original: Option<Theme>,
    /// The open `/effort` picker modal; while `Some`, it captures every key.
    pub(crate) effort_selector: Option<EffortSelector>,
    /// The open `/commands` picker modal; while `Some`, it captures every key.
    pub(crate) command_selector: Option<CommandSelector>,
    /// The open `/login` modal (provider list, then masked key entry); while
    /// `Some`, it captures every key (and pasted text, for the key field).
    pub(crate) login_modal: Option<LoginModal>,
    /// Monotonic id for browser logins — bumped per launch so a stale/duplicate
    /// login's late result is rejected by [`LoginModal::Authorizing`].
    pub(crate) next_login_id: u64,
    /// The in-flight browser-login task, so cancelling authorization can
    /// `abort()` it — which drops its callback listener (freeing the localhost
    /// port for a retry) and prevents an abandoned flow from still saving tokens.
    pub(crate) browser_login_task: Option<tokio::task::JoinHandle<()>>,
    /// The running user `!command`, if any — Esc cancels it.
    pub(crate) user_shell: Option<UserShell>,
    /// Discovered `:command` prompt templates for the current cwd, for the
    /// completion popup (refreshed on cwd change and `/reload`; the send path
    /// re-discovers on its own, so a stale list only affects completion).
    pub(crate) commands: Vec<hrdr_app::Command>,
    /// Discovered `SKILL.md` bundles for the current cwd — the other half of the
    /// `:name` namespace, refreshed alongside `commands`. The invalid ones ride
    /// along because the `/commands` picker shows them with their reason.
    pub(crate) skills: hrdr_app::DiscoveredSkills,
    /// Monotonic generation for command/skill discovery. Bumped on every
    /// `/cwd`, `/reload`, or background discovery kickoff so a late startup
    /// scan never overwrites a newer directory's or reload's set.
    extensions_generation: u64,
    /// Memoized completion popup: the last editor content + generation that
    /// [`active_completions`](Self::active_completions) was computed for, and
    /// its result. Without this, a frame that draws with an unchanged input
    /// re-scans and re-ranks the `@file` index (up to 20,000 entries) again —
    /// once per frame and once per keystroke. Recomputed whenever the content
    /// or the generation changes.
    completion_cache: Option<(String, u64, Option<Completions>)>,
    /// Bumped by every site that mutates what [`active_completions`](Self::active_completions)
    /// reads — `commands`, `skills`, the sub-agent names, or `file_index` — so a
    /// stale cache entry (same content, changed inputs) is never served.
    completion_generation: u64,
    /// Whether this session may read project-scoped commands and skills at all
    /// — the session agent's own [`hrdr_agent::Agent::project_instructions`],
    /// which every discovery this frontend runs has to be given (completion
    /// popup, `/commands` picker, and the `:name` expansion on submit).
    ///
    /// Read once at construction and kept: the agent derives it from its
    /// sandbox mode and never changes it, and the send path cannot take the
    /// agent's lock — a running turn holds it, which is exactly when a steer is
    /// typed.
    pub(crate) project_instructions: hrdr_agent::ProjectInstructions,
    /// A `/goto` target message number, resolved to a scroll offset at draw.
    pub(crate) pending_goto: Option<usize>,
    /// A transcript index whose block should be pulled to the top of the
    /// viewport at the next draw. Set when a tool block is expanded or
    /// collapsed: the row count changes under the reader, and `scroll_offset` is
    /// measured from the bottom, so the block would otherwise jump.
    pub(crate) pending_scroll_entry: Option<usize>,
    /// The screen row `pending_scroll_entry` was on when clicked. The next draw
    /// keeps that chunk's top on this row (see `draw_chunks`), so expanding or
    /// collapsing a section holds the viewport steady on the line that was
    /// under the cursor instead of yanking the entry to the top.
    pub(crate) pending_scroll_row: Option<u16>,
    /// A transcript index to pull to the top of the viewport at the next draw,
    /// scrolling there if the reader is following the newest output. Set by a
    /// click on a sub-agent panel row: unlike `pending_scroll_entry`, which only
    /// holds a block still while its height changes, this one *moves* the view.
    /// Last `/find` query (also drives transcript highlighting) and the message
    /// number it last landed on (for cycling).
    pub(crate) find: hrdr_app::FindState,
    /// Ring the terminal bell when a turn finishes (after a brief minimum).
    bell: bool,
    /// Handle to the in-flight turn task; `abort()` cancels it.
    turn_handle: Option<JoinHandle<()>>,
    /// Whether `turn_handle` belongs to a compaction pass rather than a model
    /// turn, so cancelling it does not emit an unmatched `TurnEnd`.
    turn_handle_is_compaction: bool,
    /// A turn task aborted on the quit path, kept so the event loop can `await`
    /// its termination — which drops the task's future and releases the agent
    /// lock — *before* the final autosave. Without this, that save races the
    /// runtime's async teardown of the aborted task: `autosave`'s `try_lock`
    /// can still see the lock held and skip, dropping the in-progress turn.
    quit_reap: Option<JoinHandle<()>>,
    /// Messages submitted while a turn runs, delivered mid-turn ("steering").
    /// Shared with the running `Agent::run`, which drains it between rounds.
    /// Transcript scroll offset in raw lines from the natural bottom.
    /// 0 = auto-follow (pin to newest content).
    pub(crate) scroll_offset: usize,
    /// Suppresses one frame of bottom-growth scroll compensation in
    /// `ui::draw_chunks` after older history is prepended at the top
    /// (`TurnMsg::TranscriptBackfill`), so `scroll_offset` (measured from the
    /// bottom) keeps the exact same visible lines in view with zero jump.
    pub(crate) skip_scroll_growth_pin: bool,
    /// Height of the transcript area as measured during the last draw; used
    /// by key handlers to compute half-page scroll amounts.
    pub(crate) transcript_height: u16,
    /// Max entries kept in the display transcript before oldest are evicted
    /// from the front (keeping welcome heads). Default 500.
    scrollback: usize,
    /// Max scroll offset (rows from bottom to the very top) from the last draw;
    /// lets `Home` jump to the top and bound scrolling.
    pub(crate) max_scroll: usize,
    /// Shared TODO list updated live by the todo tools.
    pub(crate) todos: Arc<Mutex<Vec<Todo>>>,
    /// Shared goal updated live by the goal tools (persisted with the
    /// session so a resume keeps the standing intention).
    pub(crate) goal: Arc<Mutex<Option<hrdr_agent::Goal>>>,
    /// Shared recurring-reminder list updated live by the cron tools
    /// (persisted with the session; schedulers re-armed on resume).
    pub(crate) crons: Arc<Mutex<Vec<hrdr_agent::Cron>>>,
    /// Count of completed turns, used to age out finished TODO items.
    todo_turn: u64,
    /// Turn (in `todo_turn` units) each completed TODO was first seen finished,
    /// keyed by content. Completed items are pruned `todo_ttl` turns after that
    /// so the list doesn't accrete stale checkmarks.
    todo_completed_at: HashMap<String, u64>,
    /// Turns a completed TODO stays visible before pruning (config `todo_ttl`).
    todo_ttl: u64,
    /// Active TODO rows the panel lists before folding the rest behind its
    /// `more` row (config `todo_panel_max_items`).
    pub(crate) todo_panel_max_items: usize,
    /// The running turn's mailbox. `Agent::run` drains it before each request —
    /// i.e. right after a round's tool results — so a queued message rides in
    /// with them. Empty when no turn is running.
    mailbox: std::sync::Arc<hrdr_agent::Mailbox>,
    /// Discovery and peer delivery for this session (`session_messaging`).
    pub(crate) messaging: messaging::MessagingState,
    /// A turn finished and the user has not interacted since: the terminal
    /// title shows it as done until they do.
    turn_unseen: bool,
    /// A slash command's data output (`/status`, `/cost`, `/help`, …) shown
    /// in an Esc-dismissible popup. `None` when nothing is open.
    pub(crate) popup: Option<NoticePopup>,
    /// Highest diagnostics-ring id this app has acknowledged. The unseen-warning
    /// toast compares the ring's latest id against it; `/errors` advances it.
    /// Starts at `0`, not at the ring's current id, so a record captured before
    /// the app existed — the temp-dir fallback, "could not open …" — still toasts
    /// once instead of being pre-acknowledged.
    pub(crate) errors_seen: u64,
    /// When the unseen-diagnostics toast last fired. A stream of warnings (a
    /// build, say) would otherwise reset one toast on every poll, so a new batch
    /// waits out [`ERROR_TOAST_COOLDOWN`] and then raises a single toast.
    pub(crate) errors_toast_at: Option<Instant>,
    /// Screen rect of the "↓ Press END ↓" button (jump to newest output), set
    /// during draw while scrolled up so mouse clicks can hit-test against it.
    /// `None` when following.
    pub(crate) end_button: Option<HitRect>,
    /// Screen rect of the "↑ Press HOME ↑" button (jump to the top of the
    /// session), the sibling of [`end_button`](Self::end_button). `None`
    /// when following.
    pub(crate) home_button: Option<HitRect>,
    /// Screen rect of the status bar's running background-command count, set
    /// during draw. A click opens the command list (the same snapshot as bare
    /// `/background`). `None` when no command is running, or when the section was
    /// dropped by truncation — the counts section is laid out, not assumed.
    pub(crate) background_button: Option<HitRect>,
    /// Screen rect of the open modal page's `[X]`, set during draw. A click on
    /// it dismisses the modal exactly as Esc does. `None` when no modal is open,
    /// or when the open one has no close button (the `/login` switch).
    pub(crate) modal_close: Option<HitRect>,
    /// Queued `ask` tool requests awaiting a user answer (or abort/flush
    /// cancellation). Shared with the bridge task spawned in [`App::new`].
    pub(crate) pending_asks: Arc<Mutex<std::collections::VecDeque<hrdr_tools::AskRequest>>>,
    /// Pulsed with `notify_one()` whenever the bridge pushes a request into
    /// [`Self::pending_asks`], so [`Self::interrupt_and_flush`] wakes even while
    /// the event loop's `select!` is suspended.
    ask_arrived: Arc<tokio::sync::Notify>,
    /// View state for the open `ask` question page, built from the front of
    /// [`Self::pending_asks`].
    pub(crate) ask: Option<AskModal>,
    /// Clickable screen rects for each visible row of the open `ask` page
    /// (model options plus the fixed "Chat about this" row) → 0-based row index,
    /// replaced every painted frame and cleared on close or too-small frames.
    pub(crate) ask_hits: Vec<(HitRect, usize)>,
    /// Clickable screen rects for each visible tool block → the transcript
    /// entry it toggles, set during draw. A click anywhere on a tool group
    /// (its summary or any of its rendered calls) toggles the whole group;
    /// a click on a hidden thought's summary toggles that entry.
    pub(crate) tool_hits: Vec<(HitRect, usize)>,
    /// Tool groups the reader opened (keyed by pane and head tool-call id). While a
    /// group is open its calls render in full below its summary; a click on the
    /// summary or any of its calls toggles it. Session-lifetime view state —
    /// never persisted.
    pub(crate) tool_groups: HashMap<hrdr_app::PaneId, std::collections::HashSet<EntryId>>,
    /// Entries the reader opened to show their folded detail — a hidden
    /// thought's body or a described shell call's command — keyed by stable
    /// entry identity so pruning cannot retarget an open entry.
    pub(crate) open_entries: std::collections::HashSet<EntryId>,
    /// Process-local namespace for this App's thread-local render-cache entries.
    pub(crate) render_cache_id: u64,
    /// Monotonic view-state generation for transcript assemblies. Expansion
    /// toggles increment it instead of hashing their sets on every frame.
    pub(crate) transcript_view_revision: u64,
    /// Live blocking `task` sub-agents in the sub-agent panel, updated by the
    /// event-fold methods as `ToolStart`/`ToolOutput`/`ToolEnd` events arrive.
    /// Shared registry of *detached background* sub-agents (a clone of the
    /// agent's `ctx.background_tasks`), read live for the panel.
    pub(crate) background_tasks: Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>>,
    /// What aborting the in-flight turn does with its running tool calls — a
    /// clone of the agent's `ctx.park_intent` (see [`hrdr_tools::ParkIntent`]).
    /// Cancel is kill-only; [`Self::interrupt_and_flush`] sets `Park` first so
    /// a detachable call finishes in the background instead of dying.
    pub(crate) park_intent: Arc<AtomicU8>,
    /// The calls that same `Park` abort is letting finish instead of killing — a
    /// clone of the agent's `ctx.park_waitouts`. The flush waits for them before
    /// it launches the turn it interrupted for.
    pub(crate) park_waitouts: Arc<hrdr_tools::ParkWaitOuts>,
    /// True while [`Self::interrupt_and_flush`] is between its abort and its
    /// relaunch. The idle background-delivery wake must stay off in that window:
    /// a call finishing inside it would otherwise launch a turn of its own and
    /// take the queue the flush is holding. (In production the driver is blocked
    /// inside the flush, so this is defence in depth rather than the guarantee.)
    flush_in_flight: bool,
    /// Clickable screen rects for the live panels that close the transcript (the
    /// agent switcher's rows, the TODO list's "finished" row) → what a click on
    /// each one does. They scroll with the transcript, so the frame recomputes
    /// them every draw, exactly like [`Self::tool_hits`].
    pub(crate) row_hits: Vec<(HitRect, crate::ui::RowHit)>,
    /// Screen rect of the transcript, set during draw: the region a drag may
    /// select from, and the frame the selected text is read back out of.
    pub(crate) transcript_rect: HitRect,
    /// Screen rect of the input pane, set during draw: mouse select-to-copy
    /// works there too, not just over the transcript.
    pub(crate) input_rect: HitRect,
    /// Screen rect of the status bar block, set during draw: likewise selectable.
    pub(crate) status_rect: HitRect,
    /// The live mouse selection, if any.
    pub(crate) selection: Option<MouseSelection>,
    /// Last pointer cell reported by the terminal, for painting a hover state
    /// over whichever clickable rect it rests on. `None` until the terminal
    /// reports a mouse move, so terminals with no mouse never show hover.
    pub(crate) hover: Option<(u16, u16)>,
    /// Set when the button comes up on a real drag: the next frame — the one
    /// that has the rendered cells — harvests the selected text and copies it.
    pub(crate) pending_copy: bool,
    /// Toast notifications (copy/paste feedback), drawn over the top-right of
    /// the screen and dismissed by their own TTLs.
    pub(crate) toasts: HollerBus,
    /// Whether the TODO panel is showing the tasks that are over (completed,
    /// cancelled) as well as the ones still to do. Off by default — the panel is
    /// about what is left — and toggled by clicking its "finished" row.
    pub(crate) show_done_todos: bool,
    /// Whether the TODO panel is showing every active task rather than its first
    /// page. Off by default, and toggled by clicking the `more` row.
    pub(crate) show_all_todos: bool,
    /// Set after one idle Ctrl+C; a second consecutive Ctrl+C quits. Any other
    /// key (or a mouse action) disarms it.
    pub(crate) quit_armed: bool,
    /// Drafts put aside with Ctrl+S, newest last — an empty-box Ctrl+S pops the
    /// last one back into the composer. Session-lifetime only, like the editor
    /// buffer itself.
    pub(crate) stash: Vec<StashedDraft>,
    /// Set after one Esc pressed against something in flight; a second
    /// consecutive Esc interrupts it. Any other key (or a mouse action) disarms
    /// it, so a stray Esc can't kill a long turn.
    pub(crate) cancel_armed: bool,
    /// A `/resume` that hit a session held open by another live instance armed an
    /// offer to open a forked copy instead; carries the busy session's `(id,
    /// path)`. The next key answers: `f`/`y` forks, any other key cancels. Like
    /// [`Self::quit_armed`], a lightweight armed flag consumed by the next key.
    pub(crate) pending_fork: Option<(String, std::path::PathBuf)>,
    // ---- live inference stats (for the loader above the input) ----
    /// When the current thinking block started (for the "Thought:" footer).
    tx: mpsc::Sender<TurnMsg>,
    pub(crate) rx: Option<mpsc::Receiver<TurnMsg>>,
    pub(crate) hub_client: Option<hrdr_agent::hub::HubClientHandle>,
    hub_forwarder: Option<hub::HubForwarderGuard>,
    /// Generation of the current hub connection; bumped on every local connect
    /// and disconnect so stale deferred `HubDisconnect` events are ignored.
    hub_generation: u64,
    /// One-shot deferred disconnect for the hub-originated `/remote-control off`.
    pending_hub_disconnect: Option<HubDisconnectState>,
    /// Last registration snapshot pushed to the hub client, for dedupe.
    hub_synced_registration: Option<hrdr_agent::hub::HubSessionRegistration>,
    /// True when a hub connect was deferred until startup auto-resume settles.
    deferred_hub_connect: bool,
    /// Notices from the startup MCP connect held while startup auto-resume is
    /// pending or in flight, or an adoption switch runs, so they land after the
    /// resumed transcript instead of being replaced by it. Flushed once by
    /// [`Self::run_deferred_startup_work`].
    deferred_mcp_notices: Vec<String>,
    pub(crate) should_quit: bool,
    /// Set by a turn task that *caught* a tool panic: the process-global panic
    /// hook already tore the terminal down (left the alt screen, dropped raw
    /// mode) before `catch_unwind` recovered, so the driver must re-enter it
    /// before the next frame. The driver clears the flag once it has restored.
    terminal_lost: Arc<AtomicBool>,
}

/// The chrome's icon set. An ASCII glyph decision forces `ascii` even when
/// `icons` names something richer: the icon set is a subset of the same
/// decision, and Nerd arrows in an ASCII frame are exactly what the user asked
/// to be rid of. With Unicode glyphs, `icons` decides (unset/`auto` is Nerd:
/// there is no portable terminal-font probe).
fn icon_mode_for(ui: &hrdr_app::UiConfig, glyphs: hrdr_app::Glyphs) -> hjkl_icons::IconMode {
    if glyphs.is_ascii() {
        return hjkl_icons::IconMode::Ascii;
    }
    ui.icons
        .as_deref()
        .and_then(hjkl_icons::IconMode::from_config)
        .unwrap_or(hjkl_icons::IconMode::Nerd)
}

impl App {
    #[cfg(test)]
    pub(crate) fn new(
        config: AgentConfig,
        ui: hrdr_app::UiConfig,
        logo: &'static str,
    ) -> Result<Self> {
        Self::new_with_explicit_model(config, ui, logo, false)
    }

    #[cfg(test)]
    pub(crate) fn new_with_explicit_model(
        config: AgentConfig,
        ui: hrdr_app::UiConfig,
        logo: &'static str,
        explicit_model: bool,
    ) -> Result<Self> {
        Self::new_with_options(config, ui, logo, explicit_model, false)
    }

    pub(crate) fn new_with_options(
        mut config: AgentConfig,
        ui: hrdr_app::UiConfig,
        logo: &'static str,
        explicit_model: bool,
        defer_startup_io: bool,
    ) -> Result<Self> {
        // A new app starts a distinct set of panes but shares this thread's render
        // caches with the prior instance (notably in in-process test/preview hosts).
        crate::ui::clear_transcript_cache();
        let identity = config.model.clone();
        // Compute the env-sourced-key warning while `config` is still whole
        // (it is consumed later building the agent); pushed into the transcript
        // below alongside the other startup notices.
        let env_auth_warning = {
            let prov = config.model.provider().as_str().to_string();
            config.resolve_provider(&prov).and_then(|p| {
                hrdr_agent::api_key_env_source(&p).map(|var| {
                    format!(
                        "⚠ using the API key from ${var} (environment) for '{prov}' — \
                         this overrides any /login credential"
                    )
                })
            })
        };
        let vim_mode = ui.vim_mode;
        let theme = Theme::load(ui.theme.as_deref());
        let dir = display_dir_with_style(&config.cwd, config.unix_style_paths);
        let branch = git_branch(&config.cwd);
        let cwd_for_commands = config.cwd.clone();
        let context_window = config.context_window;
        let auto_resume = ui.auto_resume;
        let bell = ui.bell;
        let thinking = ui.thinking;
        let todo_ttl = ui.todo_ttl;
        let todo_panel_max_items = (ui.todo_panel_max_items as usize).max(1);
        let scrollback = ui.scrollback;
        let statusbar_mode = StatusBarMode::from_config(ui.statusbar.as_deref());
        let statusbar_renderer = StatusBarRenderer::from_config(ui.statusbar_renderer.as_deref());
        let status_line =
            statusline::StatusLine::new(ui.statusline_command.clone(), ui.statusline_interval_secs);
        let glyphs = ui.glyphs();
        let color_depth = ui.color_depth();
        let icon_mode = icon_mode_for(&ui, glyphs);
        let hudr_overrides = crate::hudr_status::overrides(ui.hudr.as_ref(), glyphs, color_depth);
        let base_url = config.base_url.clone();
        // Shared transcript-dir cell: handed to the agent (so the `task` tool
        // can persist sub-agent runs) and kept here to repoint at the session's
        // dir once an id is assigned (`refresh_subagent_dir`).
        let subagent_dir = Arc::new(std::sync::Mutex::new(None));
        config.child_transcript_dir = Some(subagent_dir.clone());
        let provider_usage_cache = config.provider_usage_cache.clone();
        // The user's TODO-lifetime preference lives in the UI config, but the
        // ageing itself is the agent's — hand the preference over.
        config.todo_ttl = todo_ttl;
        let cfg = config.clone();
        let messaging = messaging::MessagingState::new(cfg.session_messaging)
            .with_peers(cfg.peers.clone(), &cfg.cwd)
            .with_peer_listen_addr(cfg.peer_listen_addr.as_deref());
        let session_name = session_name::shared();
        let mut agent = Agent::new(config)?;
        session_name::register_tools(
            &mut agent,
            session_name.clone(),
            messaging.enabled_view(),
            messaging.remote_messaging(),
        );
        let (ask_queue, mut ask_rx) = hrdr_tools::AskQueue::channel();
        agent.set_ask_queue(Some(ask_queue));
        let pending_asks = Arc::new(Mutex::new(std::collections::VecDeque::new()));
        let ask_arrived = Arc::new(tokio::sync::Notify::new());
        let todos = agent.todos();
        let goal = agent.goal();
        let crons = agent.crons();
        let registry = agent.registry();
        registry.set_cross_session_messaging(messaging.cross_session_context());
        let background_tasks = agent.background_tasks();
        let park_intent = agent.park_intent();
        let park_waitouts = agent.park_waitouts();
        let project_docs_loaded = agent.project_docs().is_some();
        // The agent has already answered "may this directory's files steer this
        // session" (it is jailed, or it is not). Take that answer rather than
        // asking the trust store a second time: two derivations of one rule are
        // two answers waiting to disagree, and the frontend's is the one the
        // user types `:name` into.
        let project_instructions = agent.project_instructions();
        let (tx, rx) = mpsc::channel(TUI_EVENT_CAP);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let main_wake = registry.main_wake();
            let wake_tx = tx.clone();
            handle.spawn(async move {
                loop {
                    let notified = main_wake.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    notified.await;
                    if wake_tx.send(TurnMsg::MainMessageReady).await.is_err() {
                        break;
                    }
                }
            });
            let pending = Arc::clone(&pending_asks);
            let arrived = Arc::clone(&ask_arrived);
            let tx = tx.clone();
            handle.spawn(async move {
                while let Some(req) = ask_rx.recv().await {
                    pending.lock().unwrap().push_back(req);
                    arrived.notify_one();
                    if tx.send(TurnMsg::Ask).await.is_err() {
                        break;
                    }
                }
            });
        }
        let editor: Box<dyn TuiEditorEngine> = if vim_mode {
            Box::new(VimEngine::new())
        } else {
            Box::new(PlainEngine::new())
        };
        let welcome = if vim_mode {
            "hrdr ready (vim mode). Insert to type, Esc for Normal, Enter in Normal sends, \
             Ctrl+G opens $EDITOR. Type @path to attach a file. /help for commands; \
             /exit (Ctrl+C twice, or Ctrl+Q) to quit."
        } else {
            "hrdr ready. Type a message; Enter sends. Newline: Alt+Enter, Shift+Enter (on \
             terminals that report it), or a trailing backslash then Enter. Ctrl+G opens \
             $EDITOR. Type @path to attach a file. /help for commands; /exit (Ctrl+C twice, \
             or Ctrl+Q) to quit. Submit while a reply runs to queue follow-ups; Up on an \
             empty box takes the last one back to edit."
        };
        // The banner opens every new session; the welcome text follows it.
        // Both are chrome: a resumed session gets a fresh pair, not the saved one.
        let mut transcript = vec![Entry::header(), Entry::notice(welcome)];
        // Warn (but don't fail) if the config file exists but is invalid — the
        // running config has already fallen back to defaults + env in that case.
        if let Some(warning) = hrdr_app::startup_config_warning(&ui) {
            transcript.push(Entry::notice(warning));
        }
        // Surface when the API key hrdr will use is coming from an environment
        // variable (rather than `/login` or config): a stray `OPENAI_API_KEY`
        // silently overriding a stored credential should be visible. Computed
        // early (see `env_auth_warning` above) so `config` is still un-moved.
        if let Some(warning) = env_auth_warning {
            transcript.push(Entry::notice(warning));
        }
        if project_docs_loaded {
            transcript.push(Entry::notice(hrdr_app::PROJECT_DOCS_LOADED_MSG));
        }
        // The main agent's state *is* its pane's state — its model, its endpoint,
        // its counters and its transcript, held exactly the way a sub-agent's are.
        // The opening chrome (banner + welcome) is seeded straight into it.
        let state = hrdr_app::SessionState {
            model: identity,
            base_url,
            transcript,
            usage: hrdr_app::SessionUsage {
                context_window,
                ..Default::default()
            },
            ..Default::default()
        };
        let (commands, skills) = if defer_startup_io {
            (Vec::new(), hrdr_app::DiscoveredSkills::default())
        } else {
            (
                hrdr_app::discover_commands(&cwd_for_commands, project_instructions),
                hrdr_app::discover_skills(&cwd_for_commands, project_instructions),
            )
        };
        let (config_mtime, config_len) = current_config_stamp();
        let file_watch =
            hrdr_app::FileWatchTracker::new(cwd_for_commands.clone(), cfg.unix_style_paths);
        let mut app = Self {
            agent: Arc::new(tokio::sync::Mutex::new(agent)),
            subagent_dir,
            session_name,
            registry,
            active_subagent_identity: None,
            panes: {
                let mut panes = hrdr_app::PaneSet::new();
                *panes.main_mut().state_mut() = state;
                panes
            },
            panes_synced: false,
            session_notice_pending: false,
            session_save_error: None,
            pending_save: None,
            pending_full: false,
            round_cursor: None,
            save_in_flight: false,
            save_gen: 0,
            save_done_rx: None,
            exit_save_errors: Vec::new(),
            active_lock: None,
            pending_reservation: None,
            editor,
            theme,
            logo,
            header_anchor: Instant::now(),
            logo_visible: false,
            statusbar_mode,
            statusbar_renderer,
            hudr_overrides,
            hudr_bar: statusline::HudrBar::default(),
            status_line,
            terminal_width: 0,
            vim_mode,
            dir,
            dir_cwd: cwd_for_commands.clone(),
            branch,
            icon_mode,
            glyphs,
            color_depth,
            // The first frame is drawn from scratch, so nothing needs clearing.
            repaint: false,
            cfg,
            launch_overrides: hrdr_app::LaunchOverrides::default(),
            explicit_model,
            defer_startup_io,
            auto_resume_generation: 0,
            transcript_backfill_generation: 0,
            auto_resume_in_flight: false,
            pending_auto_resume: auto_resume && defer_startup_io,
            deferred_startup_checks: false,
            adoption_switch: None,
            switch_tokens: AtomicU64::new(0),
            config_mtime,
            config_len,
            clipboard: Clipboard::new().ok(),
            pending_attachments: Vec::new(),
            paste_seq: 0,
            completion_idx: 0,
            suppress_completions: false,
            history: hrdr_app::HistoryBrowser::load(),
            file_index: Vec::new(),
            file_index_cwd: None,
            file_index_building: false,
            file_index_dirty: false,
            file_watcher: None,
            file_watcher_generation: 0,
            file_watch,
            verbose: false,
            thinking,
            pending_edit: None,
            model_selector: None,
            model_gen: 0,
            model_loading: false,
            acp_model_loading: false,
            model_source: None,
            model_chatgpt: Vec::new(),
            model_filter_provider: None,
            acp_model_cache: std::collections::HashMap::new(),
            provider_usage: Vec::new(),
            provider_usage_cache,
            provider_usage_loading: false,
            held_startup_input: None,
            session_selector: None,
            session_rows: None,
            theme_selector: None,
            theme_original: None,
            effort_selector: None,
            command_selector: None,
            login_modal: None,
            next_login_id: 0,
            browser_login_task: None,
            user_shell: None,
            commands,
            skills,
            extensions_generation: 0,
            completion_cache: None,
            completion_generation: 0,
            project_instructions,
            pending_goto: None,
            pending_scroll_entry: None,
            pending_scroll_row: None,
            find: hrdr_app::FindState::default(),
            bell,
            turn_handle: None,
            turn_handle_is_compaction: false,
            quit_reap: None,
            scroll_offset: 0,
            skip_scroll_growth_pin: false,
            home_button: None,
            transcript_height: 24,
            scrollback,
            max_scroll: 0,
            todos,
            goal,
            crons,
            todo_turn: 0,
            todo_completed_at: HashMap::new(),
            todo_ttl,
            todo_panel_max_items,
            mailbox: hrdr_agent::Mailbox::new(),
            messaging,
            turn_unseen: false,
            popup: None,
            errors_seen: 0,
            errors_toast_at: None,
            end_button: None,
            background_button: None,
            modal_close: None,
            pending_asks,
            ask_arrived,
            ask: None,
            ask_hits: Vec::new(),
            tool_hits: Vec::new(),
            tool_groups: HashMap::new(),
            open_entries: std::collections::HashSet::new(),
            render_cache_id: fresh_render_cache_id(),
            transcript_view_revision: 0,
            transcript_rect: HitRect {
                x: 0,
                y: 0,
                w: 0,
                h: 0,
            },
            input_rect: HitRect {
                x: 0,
                y: 0,
                w: 0,
                h: 0,
            },
            status_rect: HitRect {
                x: 0,
                y: 0,
                w: 0,
                h: 0,
            },
            selection: None,
            hover: None,
            pending_copy: false,
            toasts: HollerBus::new(),
            background_tasks,
            park_intent,
            park_waitouts,
            flush_in_flight: false,
            row_hits: Vec::new(),
            show_done_todos: false,
            show_all_todos: false,
            quit_armed: false,
            cancel_armed: false,
            stash: Vec::new(),
            pending_fork: None,
            tx,
            rx: Some(rx),
            hub_client: None,
            hub_forwarder: None,
            hub_generation: 0,
            pending_hub_disconnect: None,
            hub_synced_registration: None,
            deferred_hub_connect: false,
            deferred_mcp_notices: Vec::new(),
            should_quit: false,
            terminal_lost: Arc::new(AtomicBool::new(false)),
        };
        // The session's agent joins the registry alongside every delegated one, so
        // the frontend can build its view the same way for all of them.
        app.publish_main_agent();
        // Watch the working tree so a change to it (a new file, a `git pull`)
        // invalidates the `@file` completion index instead of leaving the cached
        // snapshot stale forever. Re-armed on every cwd change.
        app.arm_file_watcher(&cwd_for_commands);
        if auto_resume && !defer_startup_io {
            app.auto_resume_latest();
        }
        if app.cfg.hub.auto_connect && !defer_startup_io {
            app.auto_connect_hub();
        }
        Ok(app)
    }

    /// Carry the launch command line's explicit overrides into every later
    /// config reload; a flag the user typed outranks the file's value.
    pub(crate) fn set_launch_overrides(&mut self, overrides: hrdr_app::LaunchOverrides) {
        self.launch_overrides = overrides;
    }

    /// Put the session's agent in the registry, and keep its chrome there in step
    /// with the pane's state.
    ///
    /// The registry is what a pane is built from — for the main agent as much as a
    /// delegated one — so a `/model` switch, a resume, or a `/clear` has to land
    /// there, or the next frame would quietly restore the old values.
    pub(crate) fn publish_main_agent(&mut self) {
        let (reference, base_url, usage) = {
            let s = self.state();
            (s.model.clone(), s.base_url.clone(), s.usage.clone())
        };
        // The live registry still carries the identity as two values (it is shared
        // with the agent side, which has its own reasons); it is taken apart here, at
        // the edge, and nowhere else.
        self.registry.register_session(
            self.agent.clone(),
            self.mailbox.clone(),
            reference.model().to_string(),
            Some(reference.provider().to_string()),
            base_url,
            usage.clone(),
        );
        // The *counters* are the frontend's to seed (a resumed session carries them,
        // a `/clear` resets them). What the agent is **running on** — model,
        // provider, endpoint — is not: the agent publishes that itself, from what it
        // is actually pointed at (`Agent::attach_live`). A copy kept here is a copy
        // that can be wrong, and one that was: a resumed session's provider label
        // reached the status bar while the agent kept talking to the endpoint it
        // launched with.
        self.registry
            .update(hrdr_agent::MAIN_KEY, |e| e.usage = usage);
        // Adopt the entry (idempotent) so every later change republishes into it.
        let agent = self.agent.clone();
        let live = self.registry.clone();
        if let Ok(mut a) = agent.try_lock() {
            a.attach_live(live, hrdr_agent::MAIN_KEY);
        } else {
            tokio::spawn(async move {
                agent.lock().await.attach_live(live, hrdr_agent::MAIN_KEY);
            });
        }
    }

    /// Start the checks a session opens with — the endpoint health check, the
    /// context-window probe and the `session_start` hooks — once startup
    /// `auto_resume` has decided which session this is.
    ///
    /// Each one asks about the session in place when it starts: the model, the
    /// endpoint, the cwd. While the auto-resume lookup is pending or in flight
    /// that is still the launch config's fresh session, which a resume is about
    /// to replace, and while the resumed session's identity switch is in flight
    /// the agent is still on the launch model. So they wait, and
    /// [`Self::run_deferred_startup_work`] starts them against the session that
    /// is in place once both have settled.
    pub(crate) fn spawn_startup_checks(&mut self) {
        if self.auto_resume_pending() || self.adoption_switch.is_some() {
            self.deferred_startup_checks = true;
            return;
        }
        self.deferred_startup_checks = false;
        self.spawn_health_check();
        self.spawn_context_probe();
        self.spawn_session_start_hooks();
    }

    /// Run the startup work held back while startup `auto_resume` was pending or
    /// in flight — the startup checks, a deferred hub connect and the MCP
    /// connect's notices (shown after any resumed transcript replaced the
    /// startup one) — and once an adopted session's identity switch lands.
    /// Called wherever it settles: the lookup's result was applied or dropped,
    /// or user input, `/new`, a resume, a fork or a `/cwd` change cancelled it.
    /// A no-op while either is still outstanding, and when nothing was held
    /// back.
    pub(crate) fn run_deferred_startup_work(&mut self) {
        if self.deferred_startup_checks {
            self.spawn_startup_checks();
        }
        if !self.auto_resume_pending() && self.adoption_switch.is_none() {
            let notices = std::mem::take(&mut self.deferred_mcp_notices);
            if !notices.is_empty() {
                self.apply_mcp_connect_notices(notices);
            }
        }
        self.maybe_connect_deferred_hub();
    }

    /// Probe the session agent's endpoint (list its models) on a background task
    /// and post a warning if it's unreachable or doesn't advertise the agent's
    /// model. Stays silent on success so it doesn't clutter the transcript.
    pub(crate) fn spawn_health_check(&self) {
        let agent = self.agent.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            if let Some(warning) = hrdr_app::endpoint_health_warning(agent).await {
                let _ = tx.send(TurnMsg::System(warning)).await;
            }
        });
    }

    /// Ask the endpoint what the model's context window is, on a background task.
    ///
    /// Only when nothing has already supplied one — a `context_window` in the
    /// config, on the provider entry, or restored from the session all pin it,
    /// and the user chose those deliberately. Without this the status bar's
    /// gauge had no "of Y" side on any endpoint that doesn't declare a window
    /// up front, because the only other probe ran on a `/model` switch.
    pub(crate) fn spawn_context_probe(&self) {
        if self.state().usage.context_window.is_some() {
            return;
        }
        let agent = self.agent.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            // Name the model under the same lock as the probe, so the answer says
            // which model it is about.
            let probed = {
                let a = agent.lock().await;
                let model = a.model_ref().clone();
                a.probe_context_window().await.map(|w| (model, w))
            };
            if let Some((model, w)) = probed {
                // The startup probe is the *session* agent's, whatever is on screen.
                let _ = tx
                    .send(TurnMsg::ContextWindow(hrdr_app::PaneId::MAIN, model, w))
                    .await;
            }
        });
    }

    /// Fire the `session_start` lifecycle hooks on a background task; any
    /// failures surface as system lines. A no-op without configured hooks.
    pub(crate) fn spawn_session_start_hooks(&self) {
        let agent = self.agent.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let notes = agent
                .lock()
                .await
                .run_session_hooks(hrdr_tools::HookEvent::SessionStart)
                .await;
            for note in notes {
                let _ = tx.send(TurnMsg::System(note)).await;
            }
        });
    }

    /// Run the `session_end` lifecycle hooks on the quit path. Awaited — the
    /// process is about to exit, so a spawned task would be killed mid-hook;
    /// each hook's own timeout bounds the wait. Their output has nowhere to
    /// go (the terminal is being restored), so notes are dropped.
    pub(crate) async fn run_session_end_hooks(&self) {
        // The quit path reaped any turn first, so the lock should be free; if
        // something still holds it, skipping beats hanging the exit.
        if let Ok(a) = self.agent.try_lock() {
            let _ = a.run_session_hooks(hrdr_tools::HookEvent::SessionEnd).await;
        }
    }

    /// Start the shared config-file watch, piping change pings into the UI
    /// loop (dedup happens in [`Self::maybe_reload_config`]'s stamp guard).
    /// The returned guard must be kept alive for the watch to stay active.
    pub(crate) fn start_config_watch(&self) -> hrdr_app::ConfigWatcherGuard {
        let tx = self.tx.clone();
        hrdr_app::watch_config(move || {
            // Sync watcher callback — can't await. A dropped ping (channel
            // momentarily full) is harmless: the stamp guard in
            // `maybe_reload_config` re-checks on the next wake anyway.
            let _ = tx.try_send(TurnMsg::ConfigChanged);
        })
    }

    pub(crate) fn on_key(&mut self, key: KeyEvent) -> Action {
        self.note_user_input();
        if key.kind == KeyEventKind::Release {
            return Action::None;
        }

        // Each double-press confirmation survives only its own key: any other
        // key breaks the sequence and disarms it.
        let is_ctrl_c =
            key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');
        if !is_ctrl_c {
            self.quit_armed = false;
        }
        if key.code != KeyCode::Esc {
            self.cancel_armed = false;
        }
        // A mouse selection is anchored to cells of the frame it was drawn on;
        // typing is about to redraw them.
        self.selection = None;

        // A `/resume` refused a session held open elsewhere and armed an offer to
        // open a forked copy: `f`/`y` forks, any other key cancels (and is then
        // handled normally — we don't swallow unrelated input). Mirrors the
        // `quit_armed` armed-flag pattern.
        if self.pending_fork.is_some() {
            let confirm = key.modifiers.is_empty()
                && matches!(key.code, KeyCode::Char('f') | KeyCode::Char('y'));
            if confirm {
                let (id, path) = self.pending_fork.take().expect("just checked is_some");
                self.fork_session(id, &path);
                return Action::None;
            }
            self.pending_fork = None;
        }

        // The `ask` question page outranks every other modal and owns every key
        // while open; nothing falls through to selectors, popups, or chords.
        if self.ask_open() {
            return self.ask_key(key);
        }

        // The `/model` selector modal captures every key while it is open.
        if self.model_selector.is_some() {
            self.model_selector_key(key);
            return Action::None;
        }

        // Likewise the `/resume` session picker and the `/theme` picker.
        if self.session_selector.is_some() {
            self.session_selector_key(key);
            return Action::None;
        }
        if self.theme_selector.is_some() {
            self.theme_selector_key(key);
            return Action::None;
        }
        if self.effort_selector.is_some() {
            self.effort_selector_key(key);
            return Action::None;
        }
        if self.command_selector.is_some() {
            self.command_selector_key(key);
            return Action::None;
        }
        if self.login_modal.is_some() {
            self.login_modal_key(key);
            return Action::None;
        }

        // The notice popup (a slash command's data output) captures keys while
        // it is open: Esc (or Ctrl+C) dismisses, Up/Down scroll.
        if self.popup.is_some() {
            self.popup_key(key);
            return Action::None;
        }

        // `F3` opens the interactive `/background` command list (alongside
        // `/background`, the status-bar count, and the panel's `… N more` row).
        // Handled before the editor so it works in both plain and vim modes.
        if key.code == KeyCode::F(3) && key.modifiers.is_empty() {
            self.background_cmd("");
            return Action::None;
        }

        // Ctrl+Enter — "send now": submit the composer and deliver the focused
        // pane's queued messages at once. Intercepted here, before the editor, so
        // it works in plain mode and in vim Insert alike: plain's Enter submits
        // (this has to be told apart from it, which is why `wants_submit`
        // excludes `ctrl`), and the vim engine would insert a newline because it
        // excludes Ctrl. A terminal that does not report modifiers cannot tell
        // it from Enter, the same limitation Shift+Enter has.
        if key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Action::Flush;
        }

        // Completion popup (slash command, `@` mention, argument): Tab and Enter
        // both accept the selection into the input; Up/Down move it. Neither
        // submits — accepting the completion and sending the message are two
        // distinct presses, so Enter here just fills the box and the *next* Enter
        // (with nothing left to accept) sends it. Tab keeps the popup live so a
        // command's argument completions can follow; Enter suppresses it so the
        // next Enter submits — typing anything clears that and completions return.
        if key.modifiers.is_empty()
            && let Some(comp) = self.active_completions()
        {
            let last = comp.items.len() - 1;
            match key.code {
                KeyCode::Tab => {
                    self.apply_completion(&comp, self.completion_idx.min(last), true);
                    self.completion_idx = 0;
                    return Action::None;
                }
                KeyCode::Up => {
                    self.completion_idx = self.completion_idx.min(last).saturating_sub(1);
                    return Action::None;
                }
                KeyCode::Down => {
                    self.completion_idx = (self.completion_idx.min(last) + 1).min(last);
                    return Action::None;
                }
                KeyCode::Enter => {
                    let idx = self.completion_idx.min(last);
                    // A mention is part of composing a message, and a suggestion
                    // the user has not yet typed in full is something to accept —
                    // in both cases Enter fills the input and does NOT submit; the
                    // next Enter (popup now suppressed) sends it. Only a command or
                    // argument the user already typed in full has nothing left to
                    // accept, so Enter there submits in one press, as before.
                    let accept_only = matches!(comp.kind, CompletionKind::Mention { .. })
                        || !self.completion_is_exact(&comp, idx);
                    if accept_only {
                        self.apply_completion(&comp, idx, true);
                        self.completion_idx = 0;
                        self.suppress_completions = true;
                        return Action::None;
                    }
                }
                _ => {}
            }
        }

        // Ctrl+C / Ctrl+Q / Ctrl+G, plus vim-mode scroll.
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                // Ctrl+C, most-local-first: clear a non-empty input box, else
                // interrupt what is in flight, else arm quit — and a second
                // consecutive Ctrl+C on that armed, idle, empty state quits.
                KeyCode::Char('c') => {
                    // A pasted image is part of the half-written message, so a
                    // box holding one is not empty: Ctrl+C discards it with the
                    // text, and the bytes go with it.
                    if !self.composer_is_empty() {
                        self.editor.set_content("");
                        self.pending_attachments.clear();
                        self.quit_armed = false;
                    } else if self.cancel_in_flight() {
                        self.quit_armed = false;
                    } else if self.quit_armed {
                        self.request_quit();
                    } else {
                        self.quit_armed = true;
                    }
                    return Action::None;
                }
                // Ctrl+Q is an immediate, deliberate quit.
                KeyCode::Char('q') => {
                    self.request_quit();
                    return Action::None;
                }
                // Ctrl+L clears + repaints the screen (fix terminal corruption).
                KeyCode::Char('l') => return Action::Redraw,
                // Ctrl+S puts the draft aside and takes it back: a composer with
                // anything in it is pushed onto the stash and cleared, an empty
                // one pops the newest draft back. A stack, so several drafts can
                // wait at once (last stashed is first back).
                //
                // The whole composer travels, text and attachments together —
                // and a box holding only a pasted image counts as a draft here
                // for the same reason it does for Ctrl+C
                // ([`Self::composer_is_empty`]). Popping onto it would have to
                // either merge the image into an unrelated draft or discard it.
                KeyCode::Char('s') => {
                    if self.composer_is_empty() {
                        if let Some(stashed) = self.stash.pop() {
                            self.editor.replace_content(&stashed.text);
                            self.pending_attachments = stashed.attachments;
                        }
                    } else {
                        self.stash.push(StashedDraft {
                            text: self.editor.content(),
                            attachments: std::mem::take(&mut self.pending_attachments),
                        });
                        self.editor.set_content("");
                    }
                    return Action::None;
                }
                // Ctrl+] pastes the clipboard into the input, for terminals
                // (and remote sessions) where the terminal's own paste doesn't
                // reach the app as a bracketed paste.
                KeyCode::Char(']') => {
                    self.paste_clipboard();
                    return Action::None;
                }
                // Ctrl+G: hand the buffer off to $EDITOR (only when idle).
                KeyCode::Char('g') if !self.running() => return Action::OpenEditor,
                // Transcript scroll — Ctrl+U/Ctrl+D in vim Normal mode only,
                // and only while idle: after `d`, Ctrl+D is the operator's
                // motion (plain mode, always inserting, uses these for line
                // editing; PageUp/Down scroll).
                //
                // Ctrl+D used to quit on an empty input, shell-style, and that
                // arm sat above this one so it won even in Normal mode. It is
                // gone: a key whose meaning flips between "scroll" and "end the
                // session" on whether the box happens to be empty is one
                // keystroke from ending a session by accident, and the two keys
                // are a pair — Ctrl+U never quit anything. Quitting is Ctrl+Q,
                // Ctrl+C twice, or `/exit`, all of which say so.
                KeyCode::Char('u') if self.editor.is_idle() && !self.editor.is_insert() => {
                    let half = (self.transcript_height / 2).max(1) as usize;
                    self.scroll_offset = self.scroll_offset.saturating_add(half);
                    return Action::None;
                }
                KeyCode::Char('d') if self.editor.is_idle() && !self.editor.is_insert() => {
                    let half = (self.transcript_height / 2).max(1) as usize;
                    self.scroll_offset = self.scroll_offset.saturating_sub(half);
                    return Action::None;
                }
                _ => {}
            }
        }

        // Esc interrupts what is in flight — a turn or a user `!command` — but
        // only on a second consecutive press, so a stray Esc can't kill a long
        // turn. Only while the editor is idle: in vim, Esc first leaves Insert
        // or Visual, or drops a half-typed chord or search (plain: always idle,
        // since Esc is otherwise unused).
        if key.code == KeyCode::Esc
            && key.modifiers.is_empty()
            && self.editor.is_idle()
            && self.in_flight()
        {
            if std::mem::take(&mut self.cancel_armed) {
                self.cancel_in_flight();
            } else {
                self.cancel_armed = true;
            }
            return Action::None;
        }

        // Transcript scroll: PageUp/PageDown (any mode); End follows the output
        // when scrolled up (otherwise End falls through to the editor's line-end).
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::PageUp => {
                    let page = self.transcript_height.max(1) as usize;
                    self.scroll_offset = self.scroll_offset.saturating_add(page);
                    return Action::None;
                }
                KeyCode::PageDown => {
                    let page = self.transcript_height.max(1) as usize;
                    self.scroll_offset = self.scroll_offset.saturating_sub(page);
                    return Action::None;
                }
                KeyCode::End if self.scroll_offset > 0 => {
                    self.scroll_offset = 0; // resume following the newest output
                    return Action::None;
                }
                KeyCode::Home if self.scroll_offset < self.max_scroll => {
                    self.scroll_offset = self.max_scroll; // jump to the top of the session
                    return Action::None;
                }
                // Up on an EMPTY box takes back a message still waiting to be
                // said, before it falls through to history — see
                // [`Self::take_queued_into_input`].
                KeyCode::Up if self.editor.content().trim().is_empty() => {
                    if !self.take_queued_into_input() {
                        self.history_prev();
                    }
                    return Action::None;
                }
                // Up/Down recall previous submissions (readline-style), always —
                // even for multi-line entries, so the arrows never get stuck
                // moving the cursor inside a recalled multi-line item.
                KeyCode::Up => {
                    self.history_prev();
                    return Action::None;
                }
                KeyCode::Down => {
                    self.history_next();
                    return Action::None;
                }
                _ => {}
            }
        }

        // Convert to the seam's renderer-agnostic key (None = release event,
        // which must not reach the engines).
        let Some(ekey) = hrdr_editor::key_from_crossterm(&key) else {
            return Action::None;
        };
        // The engine decides whether this key submits (vim: Enter in Normal;
        // plain: Enter without a newline modifier / trailing backslash).
        if self.editor.wants_submit(&ekey) {
            let input = self.editor.content();
            return self.submit_input(input);
        }

        self.suppress_completions = false;
        self.editor.feed_key(ekey);
        if let Some(why) = self.editor.take_notice() {
            self.toasts.warn(why);
        }
        Action::None
    }

    /// Act on one line of input — the single path everything the user can *say* to
    /// hrdr goes down, whichever way they said it.
    ///
    /// A `/name` slash command, a `:name` prompt command, a `!shell` escape, a quit
    /// word, or a message for the model: the rules for telling them apart, and the
    /// routing that follows,
    /// live here and nowhere else. `Enter` in the input box is one caller; a
    /// command handed to hrdr on the command line (`hrdr /new`) is another, and it
    /// gets exactly the behaviour typing it would.
    pub(crate) fn submit_input(&mut self, input: String) -> Action {
        self.submit_input_routed(input, false)
    }

    /// The routing [`Self::submit_input`] performs, plus the one caller-specific
    /// rule: a line handed to hrdr on the command line (`hold_while_picker`) waits
    /// when a refused-default picker is open, but only if it would otherwise become
    /// a model turn. A command is never held — it has no model to wait for.
    fn submit_input_routed(&mut self, input: String, hold_while_picker: bool) -> Action {
        self.route_submitted_input(input, hold_while_picker, false)
            .unwrap_or(Action::None)
    }

    /// Route a Prompt command from the authenticated hub through the same
    /// slash/`!`/queue routing as local input, without consuming the local
    /// composer draft, history or pending attachments.
    pub(in crate::app) fn route_hub_prompt(&mut self, input: String) -> Result<(), String> {
        self.route_submitted_input(input, false, true).map(|_| ())
    }

    /// The routing [`Self::submit_input`] performs, plus the one caller-specific
    /// rule: a line handed to hrdr on the command line (`hold_while_picker`) waits
    /// when a refused-default picker is open, but only if it would otherwise become
    /// a model turn. A command is never held — it has no model to wait for.
    ///
    /// `from_hub` leaves the local composer, history and pending attachments
    /// untouched and returns an error for input that was not accepted.
    fn route_submitted_input(
        &mut self,
        input: String,
        hold_while_picker: bool,
        from_hub: bool,
    ) -> Result<Action, String> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return if from_hub {
                Err("prompt must not be empty".to_string())
            } else {
                Ok(Action::None)
            };
        }
        if !from_hub {
            self.record_history(&input);
        }
        // Common quit commands exit the session instead of being sent.
        if is_quit_command(trimmed) {
            if from_hub {
                self.request_quit_from_hub();
            } else {
                self.request_quit();
            }
            return Ok(Action::None);
        }
        // `!command` — the user-initiated shell escape: run it detached as a
        // background command (no sandbox, no guardrails, no transcript tool
        // block), and let its output reach the model as a normal background
        // delivery. `:!command` is the same escape under the ex-style
        // prefix — vim muscle memory means the shell, never a command named
        // `!`.
        if let Some(cmd) = trimmed
            .strip_prefix('!')
            .or_else(|| trimmed.strip_prefix(":!"))
        {
            let cmd = cmd.trim().to_string();
            if !from_hub {
                self.editor.set_content("");
                self.scroll_offset = 0;
            }
            if cmd.is_empty() {
                let msg = "usage: !<shell command>  (e.g. !git status)".to_string();
                if !from_hub {
                    self.system(msg.clone());
                }
                return Err(msg);
            }
            return match self.user_shell_command(cmd) {
                Ok(()) => Ok(Action::None),
                Err(msg) => {
                    if !from_hub {
                        self.system(msg.clone());
                    }
                    Err(msg)
                }
            };
        }
        // Slash commands are handled locally, not sent to the model.
        let slash_handled = if trimmed.starts_with('/') {
            if from_hub {
                self.handle_hub_slash(trimmed)?
            } else {
                self.handle_slash(trimmed)
            }
        } else {
            false
        };
        if slash_handled {
            if !from_hub {
                self.editor.set_content("");
                self.scroll_offset = 0;
                if let Some(path) = self.pending_edit.take() {
                    return Ok(Action::OpenFile(path));
                }
            }
            return Ok(Action::None);
        }
        // `handle_slash` returned false: not a recognized command. If the
        // input still *looks* like an attempted slash command — a single
        // leading `/word` token, command-name-shaped (letters/digits/
        // hyphens only, no further `/` or `.`) — a typo (`/exprot`) would
        // otherwise become a full model turn instead of an error. A real
        // path-like message (`/etc/hosts looks wrong`) falls outside this
        // shape (it has another `/` or a `.`) and is sent as usual.
        if let Some(first) = input.split_whitespace().next()
            && first.len() > 1
            && first.starts_with('/')
            && first[1..]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
            && !is_known_command(first)
            && !self.is_acp_available_command(first)
        {
            let msg = format!(
                "unknown command: {first} (see /help — or drop the leading '/' to send it as a message)"
            );
            if !from_hub {
                self.editor.set_content("");
                self.scroll_offset = 0;
                self.system(msg.clone());
            }
            return Err(msg);
        }
        // A launch line that would become a model turn waits for the pick: the
        // picker that is open exists to replace the identity the account just
        // refused. Everything above already ran, so `/commands`, `!cmd` and
        // `:!cmd` keep doing their work immediately — as do quit words.
        if hold_while_picker && self.model_selector.is_some() {
            self.held_startup_input = Some(input);
            return Ok(Action::None);
        }
        self.cancel_pending_auto_resume();
        if !from_hub {
            self.editor.set_content("");
            self.scroll_offset = 0; // auto-follow on new submission
        }
        // The input box talks to whichever agent you are looking at. On a
        // sub-agent pane that means *that* sub-agent — steered if a turn is in
        // flight, or run as a fresh turn only while the run is still inside its
        // retention window.
        if !from_hub && !self.panes.active().is_main() {
            self.send_to_subagent(self.panes.active().key(), input);
            self.run_deferred_startup_work();
            return Ok(Action::None);
        }
        self.send_main_ex(&input, !from_hub)?;
        Ok(Action::None)
    }

    /// Act on the line hrdr was launched with, holding it when the session's first
    /// act is the refused-default picker.
    ///
    /// A plain message would otherwise be sent, before the first frame, on the very
    /// identity the account just refused — while the picker that exists to replace
    /// it sits on screen. It waits for that choice instead: [`Self::submit_input`]
    /// runs when the switch lands ([`Self::on_turn_msg`]), or the words go back to
    /// the input box if the picker is cancelled. A local command (`/new`, `!cmd`, a
    /// quit word) is not a prompt and runs immediately, as always; a `:name` prompt
    /// command IS one — it expands into a normal prompt — so it waits like any
    /// other message.
    pub(crate) fn submit_startup_input(&mut self, input: String) -> Action {
        self.submit_input_routed(input, true)
    }

    /// Run a user-typed `!command` as a detached background command — the same
    /// run a `shell` call with `background: true` gets. The composer comes back
    /// at once, the command streams into a background panel row and the status
    /// count, and its output reaches the model as a normal background delivery
    /// ([`Self::maybe_deliver_background`] → `drain_background`) when it
    /// finishes. It is not a tool call and leaves no transcript block.
    ///
    /// User-initiated, so hrdr's shell guardrails and sandbox don't apply — this
    /// is the user's own shell. Rejected while a turn is running, and while
    /// another `!command` is still running.
    /// `!command` — run it detached, or report why it was refused.
    pub(crate) fn user_shell_command(&mut self, command: String) -> Result<(), String> {
        if self.running() {
            return Err(
                "a turn is running — wait for it (or interrupt with Esc Esc) before running \
                 !commands"
                    .to_string(),
            );
        }
        // A finished command keeps its registry entry for `/background`, so the
        // slot being taken says nothing about whether it is still running.
        if !self.user_command_running() {
            self.user_shell = None;
        }
        // Refuse a second `!command` before anything is registered: a refused
        // command must leave no panel row and no delivery owed.
        if self.user_shell.is_some() {
            return Err(
                "a !command is already running — wait for it (or cancel with Esc Esc)".to_string(),
            );
        }
        let Some(shell) = hrdr_tools::Shell::detect() else {
            return Err(
                "no shell found — !commands need bash or a POSIX shell on PATH (on Windows, \
                 use WSL or Git Bash)"
                    .to_string(),
            );
        };
        let cwd = self.tools_cwd();
        let mut ctx = hrdr_tools::ToolContext::new(&cwd);
        ctx.max_output = 50_000;
        // Raised in step with `max_output`. The default is 50 lines, which is a
        // sensible read for the *model* and absurd for a person who just typed
        // `!git log`: the result would settle to 50 lines and a spool pointer.
        ctx.max_output_lines = 5_000;
        ctx.guardrails = Arc::new(Vec::new()); // user's own shell — no guardrails
        // The registry the panel, `/background` and the agent's
        // `drain_background` all read is the session agent's — not the private
        // one a fresh context starts with.
        ctx.background_tasks = Arc::clone(&self.background_tasks);
        // Its id comes from the session's counter, like every other entry in
        // that registry — a fresh context's own counter would hand out ids the
        // agent's entries already use.
        ctx.ids = self.registry.ids();
        // The user's own shell is not on a leash. The model's tools time out
        // because a stuck tool call hangs a turn; `!command` is the user sitting
        // at their own prompt, and `!tail -f` or `!npm run dev` must not be
        // killed at five minutes. Esc Esc is how this one ends.
        let timeout = std::time::Duration::from_secs(USER_SHELL_TIMEOUT_SECS);
        let started = hrdr_tools::start_user_command(shell, &command, timeout, true, &ctx);
        self.system(format!(
            "started background command #{} — running `{}`; it streams in the background panel, \
             and its output reaches the model when it finishes. Esc Esc cancels it.",
            started.id,
            crate::ui::expand_tabs(&started.preview)
        ));
        self.user_shell = Some(UserShell {
            bg_id: started.id,
            command,
        });
        Ok(())
    }

    /// Cancel the running `!command`: mark its background entry cancelled — so
    /// its result is never delivered, and its supervisor kills the process tree
    /// — and leave a history note saying the command didn't finish.
    pub(crate) fn cancel_user_shell(&mut self) -> UserShellCancelOutcome {
        let Some(shell) = &self.user_shell else {
            return UserShellCancelOutcome::Noop;
        };
        let cancellable = self.background_tasks.lock().is_ok_and(|tasks| {
            tasks.iter().any(|task| {
                task.id == shell.bg_id && !task.cancelled && !(task.done && task.delivered)
            })
        });
        if !cancellable {
            self.user_shell = None;
            return UserShellCancelOutcome::Noop;
        }
        let Some(shell) = self.user_shell.take() else {
            return UserShellCancelOutcome::Noop;
        };
        // What the cancel did, as the user and the model should hear it. A
        // command can end between the running check above and the cancel, and
        // the cancel then reports that from the row as it found it — so this
        // never claims a stop for work that had already finished on its own.
        let outcome = hrdr_tools::cancel_background_task(
            &self.background_tasks,
            shell.bg_id,
            std::time::SystemTime::now(),
        );
        let result = match &outcome {
            Some(hrdr_tools::CancelOutcome::AlreadyFinished(_)) => UserShellCancelOutcome::Noop,
            Some(hrdr_tools::CancelOutcome::Cancelled(row)) if row.finished_on_its_own => {
                UserShellCancelOutcome::FinishedDiscarded
            }
            _ => UserShellCancelOutcome::Stopped,
        };
        let (message, note) = cancel_reply(outcome, shell.bg_id, &shell.command);
        self.system(message);
        let Some(note) = note else {
            // The output had already reached the model, so nothing was stopped
            // and no "I cancelled it" note belongs in history.
            return result;
        };
        match self.agent.try_lock() {
            Ok(mut a) => a.push_user_note(note),
            Err(_) => {
                // A turn started while the command ran and holds the agent. The
                // note waits for the lock, landing after that turn's messages —
                // and its Done autosave persists it.
                let agent = self.agent.clone();
                tokio::spawn(async move {
                    agent.lock().await.push_user_note(note);
                });
                return result;
            }
        }
        self.autosave();
        result
    }

    /// Route pasted text: the `/login` key field takes it whole (an API key
    /// paste must not leak into the editor/history); otherwise it goes to the
    /// input editor.
    ///
    /// A terminal paste that happens to be a file path stays text, even when the
    /// path is an image — dragging a file onto a terminal and typing about it are
    /// the same keystrokes, so attaching on sight would guess at an intent the
    /// user never stated, and would have to either swallow the text they meant to
    /// send or leave a path the message now duplicates. The two deliberate
    /// spellings are already there: prefix it with `@`, or press Ctrl+]
    /// ([`Self::paste_clipboard`]), which reads the clipboard's *file* flavour.
    pub(crate) fn on_paste(&mut self, text: &str) {
        self.note_user_input();
        self.disarm();
        // A clipboard or terminal paste can be poisoned with a multi-MB blob (a
        // web page can set the text clipboard). The editor buffer is re-wrapped
        // per frame, so an unbounded paste is an allocation + O(n) wrap cost per
        // keypress afterwards — and the login-field paste later lands in the
        // auth file. Cap at a generous message size and say so.
        let chars = text.chars().count();
        let capped: String = if chars > MAX_PASTE_CHARS {
            self.toasts.warn(format!(
                "paste too large — kept the first {} of {chars} chars",
                MAX_PASTE_CHARS
            ));
            text.chars().take(MAX_PASTE_CHARS).collect()
        } else {
            text.to_string()
        };
        if let Some(LoginModal::Key { input, .. }) = &mut self.login_modal {
            input.push_str(capped.trim());
            return;
        }
        self.editor.paste(&capped);
    }

    /// Ctrl+] — paste what is on the system clipboard, whatever it turns out to
    /// be: an image or PDF becomes an attachment on the message being written,
    /// and anything else is the text paste this key has always done.
    ///
    /// One key rather than two. Every free `Ctrl+<letter>` in the input area is
    /// already spoken for by one of the two editor engines (plain: `Ctrl+A/E/W/U`;
    /// vim: `Ctrl+V` visual-block, `Ctrl+R` redo), so a second binding could only
    /// be taken from the composer — and "paste" is one intent anyway: hrdr looks
    /// at what is actually on the clipboard instead of asking the user to know.
    /// A text-only clipboard behaves exactly as it did.
    fn paste_clipboard(&mut self) {
        let cwd = self.tools_cwd();
        let stem = format!("pasted-{}", self.paste_seq + 1);
        match hrdr_app::clipboard_paste(&self.clipboard, &cwd, &stem, self.unix_style_paths()) {
            hrdr_app::ClipboardPaste::Media(a) => {
                self.paste_seq += 1;
                // "pasted …", the sibling of the text paste's "pasted N chars";
                // "attached …" is reserved for the composer's own status line and
                // the transcript row, which say what the message is carrying.
                self.toasts
                    .info(format!("pasted image {}", hrdr_app::attachment_summary(&a)));
                self.pending_attachments.push(a);
            }
            hrdr_app::ClipboardPaste::Text(text) => {
                let chars = text.chars().count();
                let pasted = text.chars().take(MAX_PASTE_CHARS).count();
                // on_paste caps and toasts the truncation itself; only the
                // success toast is this arm's own.
                self.on_paste(&text);
                if pasted == chars {
                    self.toasts.info(format!("pasted {chars} chars"));
                }
            }
            hrdr_app::ClipboardPaste::Empty => {
                self.toasts.warn("clipboard is empty");
            }
            hrdr_app::ClipboardPaste::Unavailable => {
                self.toasts.warn("clipboard unavailable");
            }
            hrdr_app::ClipboardPaste::Refused(why) => {
                self.toasts.warn(why);
            }
        }
    }

    /// Whether the composer is holding nothing at all: no text, and no
    /// attachment waiting to travel with it.
    ///
    /// A box that is textually empty but holds a pasted image is **not** empty —
    /// the bytes are as much the half-written message as the words are — and
    /// every key that acts on "the draft" has to give one answer to that or one
    /// of them drops an image another kept.
    ///
    /// `trim()` rather than `is_empty()`: the vim engine's `content()` always
    /// carries a trailing newline, even in a buffer nothing was ever typed into.
    pub(crate) fn composer_is_empty(&self) -> bool {
        self.editor.content().trim().is_empty() && self.pending_attachments.is_empty()
    }

    /// The message `input` becomes on the wire, carrying both what its own
    /// `@mentions` attached and, when `take_pending_attachments` is set, whatever
    /// the composer was holding. Remote hub input leaves the composer alone.
    ///
    /// Taking the pending attachments is what hands them over: they belong to the
    /// message from here on, so a second Enter does not send the same image
    /// twice. Every path that *sends* to the session's agent goes through here —
    /// the mid-turn steer and the fresh turn alike — so neither can quietly drop
    /// what the other carries.
    ///
    /// Nothing is noted in the transcript here: that belongs to delivery
    /// ([`Self::queue_main_ex`]), so a message the mailbox refuses can go back
    /// whole instead of leaving a row claiming an image the model never received.
    fn prepare_main_steer(
        &mut self,
        input: &str,
        take_pending_attachments: bool,
    ) -> hrdr_agent::Steer {
        let mut out = hrdr_app::prepare_outgoing_via(
            &self.agent,
            input,
            self.project_instructions,
            self.unix_style_paths(),
        );
        if take_pending_attachments {
            out.attach(std::mem::take(&mut self.pending_attachments));
        }
        out.into_steer(input.to_string())
    }

    /// Put a line in the transcript naming what a message is carrying beside its
    /// text, so an image the model was shown is visible to the reader too.
    ///
    /// A [`EntryKind::Notice`] rather than a `System` line: notices are session
    /// chrome and are never written to the session file, which is the honest
    /// shape while the attachments themselves do not survive a resume either. A
    /// persisted "attached shot.png" on a resumed session that no longer carries
    /// the bytes would be a claim about state that is no longer true.
    fn note_attachments(&mut self, attachments: &[hrdr_tools::Attachment]) {
        if attachments.is_empty() {
            return;
        }
        let lines: Vec<String> = attachments
            .iter()
            .map(|a| format!("attached {}", hrdr_app::attachment_summary(a)))
            .collect();
        // Into the conversation the message was actually sent to — which on a
        // sub-agent pane is not the main one. Replay only ever *appends* to a
        // pane's transcript, so an entry put here survives the next sync.
        self.panes
            .active_pane_mut()
            .transcript_mut()
            .push(Entry::notice(lines.join("\n")));
        self.prune_scrollback();
    }

    /// Whether an active selector modal intercepts all mouse events beyond `[X]`.
    fn selector_owns_mouse(&self) -> bool {
        self.model_selector.is_some()
            || self.session_selector.is_some()
            || self.theme_selector.is_some()
            || self.effort_selector.is_some()
            || self.command_selector.is_some()
            || matches!(self.login_modal, Some(LoginModal::Providers(_)))
    }

    /// The clickable rectangle currently under the pointer, if any.
    ///
    /// Mirrors [`Self::on_mouse`] priority: when a full-page modal owns the
    /// transcript, its `[X]` close button wins and widgets behind the modal are
    /// never hovered, while the status bar's background count stays live under
    /// a notice popup (selectors intercept all mouse events beyond `[X]`).
    /// Otherwise checks the floating jump buttons, the status bar's background
    /// count, live-panel rows, and tool/thought blocks in that order.
    pub(crate) fn hovered_rect(&self) -> Option<HitRect> {
        let (col, row) = self.hover?;
        if self.modal_owns_page() {
            if let Some(rect) = self.modal_close
                && rect.contains(col, row)
            {
                return Some(rect);
            }
            if self.ask_open() {
                if let Some((rect, _)) = self.ask_hits.iter().find(|(r, _)| r.contains(col, row)) {
                    return Some(*rect);
                }
                return None;
            }
            if !self.selector_owns_mouse()
                && let Some(rect) = self.background_button
                && rect.contains(col, row)
            {
                return Some(rect);
            }
            return None;
        }
        if let Some(rect) = self.end_button
            && rect.contains(col, row)
        {
            return Some(rect);
        }
        if let Some(rect) = self.home_button
            && rect.contains(col, row)
        {
            return Some(rect);
        }
        if let Some(rect) = self.background_button
            && rect.contains(col, row)
        {
            return Some(rect);
        }
        if let Some((rect, _)) = self.row_hits.iter().find(|(r, _)| r.contains(col, row)) {
            return Some(*rect);
        }
        if let Some((rect, _)) = self.tool_hits.iter().find(|(r, _)| r.contains(col, row)) {
            return Some(*rect);
        }
        None
    }

    /// Record the pointer's cell and report whether the hovered clickable
    /// rectangle changed. Pointer motion across non-clickable cells or within
    /// the same target returns `false` so the driver skips redrawing.
    pub(crate) fn on_mouse_moved(&mut self, col: u16, row: u16) -> bool {
        let before = self.hovered_rect();
        self.hover = Some((col, row));
        self.hovered_rect() != before
    }

    /// Clear the tracked pointer cell when a terminal resize leaves it out of
    /// bounds.
    pub(crate) fn clear_hover_if_oob(&mut self, cols: u16, rows: u16) {
        if let Some((col, row)) = self.hover
            && (col >= cols || row >= rows)
        {
            self.hover = None;
        }
    }

    /// Mouse: wheel scrolls the transcript; a left click on the follow button
    /// resumes following the newest output. Returns `true` when the event
    /// should trigger a redraw (pointer motion only redraws when the hovered
    /// clickable rect changes).
    pub(crate) fn on_mouse(&mut self, m: MouseEvent) -> bool {
        // Motion alone is the pointer passing over, not the user attending.
        if m.kind == MouseEventKind::Moved {
            return self.on_mouse_moved(m.column, m.row);
        }
        self.note_user_input();
        self.disarm();
        // A modal page's `[X]` is the mouse's Esc: dismiss the modal before any
        // other click handling, so the surface underneath it never takes the
        // click. The rect is cleared so a second click before the next frame
        // cannot fire Esc again at whatever the layout puts under the pointer.
        if let MouseEventKind::Down(MouseButton::Left) = m.kind
            && self.modal_owns_page()
            && let Some(rect) = self.modal_close
            && rect.contains(m.column, m.row)
        {
            self.modal_close = None;
            self.selection = None;
            let _ = self.on_key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Esc,
                crossterm::event::KeyModifiers::empty(),
            ));
            return true;
        }
        if self.ask_open() {
            if let MouseEventKind::Down(MouseButton::Left) = m.kind
                && let Some((_, row)) = self
                    .ask_hits
                    .iter()
                    .find(|(r, _)| r.contains(m.column, m.row))
            {
                let row = *row;
                self.selection = None;
                self.pick_ask_row(row);
            }
            return true;
        }
        if let Some(sel) = &mut self.model_selector {
            selector_wheel(sel, m.kind);
            return true;
        }
        if let Some(sel) = &mut self.session_selector {
            selector_wheel(sel, m.kind);
            return true;
        }
        if let Some(sel) = &mut self.theme_selector {
            selector_wheel(sel, m.kind);
            self.preview_selected_theme();
            return true;
        }
        if let Some(sel) = &mut self.effort_selector {
            selector_wheel(sel, m.kind);
            return true;
        }
        if let Some(sel) = &mut self.command_selector {
            selector_wheel(sel, m.kind);
            return true;
        }
        if let Some(LoginModal::Providers(sel)) = &mut self.login_modal {
            selector_wheel(sel, m.kind);
            return true;
        }
        if let Some(popup) = &mut self.popup
            && matches!(
                m.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            )
        {
            match &mut popup.kind {
                PopupKind::BackgroundList { selected, items } => {
                    if !items.is_empty() {
                        match m.kind {
                            MouseEventKind::ScrollUp => *selected = selected.saturating_sub(1),
                            MouseEventKind::ScrollDown => {
                                *selected = (*selected + 1).min(items.len() - 1);
                            }
                            _ => {}
                        }
                    }
                }
                PopupKind::Notice | PopupKind::Usage | PopupKind::BackgroundDetail { .. } => {
                    let step = MOUSE_SCROLL_LINES as u16;
                    match m.kind {
                        MouseEventKind::ScrollUp => {
                            popup.scroll = popup.scroll.saturating_sub(step);
                        }
                        MouseEventKind::ScrollDown => {
                            popup.scroll = popup.scroll.saturating_add(step).min(popup.max_scroll);
                        }
                        _ => {}
                    }
                }
            }
            return true;
        }
        match m.kind {
            MouseEventKind::ScrollUp => {
                // The rows under a selection are about to be different rows.
                self.selection = None;
                self.scroll_offset = self.scroll_offset.saturating_add(MOUSE_SCROLL_LINES);
            }
            MouseEventKind::ScrollDown => {
                self.selection = None;
                self.scroll_offset = self.scroll_offset.saturating_sub(MOUSE_SCROLL_LINES);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.selection = None;
                // The END/HOME buttons ride on the transcript, so a page over it
                // hides them; the status bar's count below the page stays live.
                if !self.modal_owns_page() {
                    if let Some(rect) = self.end_button
                        && rect.contains(m.column, m.row)
                    {
                        self.scroll_offset = 0; // jump to the newest output
                        return true;
                    }
                    if let Some(rect) = self.home_button
                        && rect.contains(m.column, m.row)
                    {
                        self.scroll_offset = self.max_scroll; // jump to the top
                        return true;
                    }
                }
                // The status bar's running-command count opens the command list.
                // Its rect is published from the laid-out bar, so this only fires
                // while the count is actually on screen.
                if let Some(rect) = self.background_button
                    && rect.contains(m.column, m.row)
                {
                    self.background_cmd("");
                    return true;
                }
                // A button going down is the start of a drag, not yet a click:
                // what it turns out to be is settled on the way up, once we know
                // whether the pointer moved. Select-to-copy works over the
                // transcript, the input pane and the status bar alike; whichever
                // area the press lands in bounds the drag.
                let area = if self.transcript_rect.contains(m.column, m.row) {
                    SelectionArea::Transcript
                } else if self.input_rect.contains(m.column, m.row) {
                    SelectionArea::Input
                } else if self.status_rect.contains(m.column, m.row) {
                    SelectionArea::Status
                } else {
                    return true;
                };
                self.selection = Some(MouseSelection {
                    anchor: (m.column, m.row),
                    head: (m.column, m.row),
                    area,
                    dragging: true,
                    moved: false,
                });
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                // `MouseSelection` is `Copy`: take it out, move the head, put it
                // back — `area_rect` borrows `self` while the selection's own
                // borrow is live, so the two cannot overlap.
                let Some(mut sel) = self.selection else {
                    return true;
                };
                if !sel.dragging {
                    return true;
                }
                let head = self.area_rect(sel.area).clamp(m.column, m.row);
                sel.moved |= head != sel.anchor;
                sel.head = head;
                self.selection = Some(sel);
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let Some(sel) = &mut self.selection else {
                    return true;
                };
                let (moved, area) = (sel.moved, sel.area);
                sel.dragging = false;
                if moved {
                    // A real drag: the next frame reads the cells under it back
                    // out and copies them.
                    self.pending_copy = true;
                } else {
                    // A click after all — the transcript's own hit targets get
                    // it. Elsewhere a click just clears the selection: pressing
                    // the input pane or status bar starts no other action.
                    self.selection = None;
                    if area == SelectionArea::Transcript {
                        self.click_transcript(m.column, m.row);
                    }
                }
            }
            _ => {}
        }
        true
    }

    /// Whether a full-page modal owns the transcript area. The popup and the
    /// selectors render over that whole region, so a click there belongs to the
    /// page and never reaches the blocks the page is covering.
    fn modal_owns_page(&self) -> bool {
        self.ask_open()
            || self.model_selector.is_some()
            || self.session_selector.is_some()
            || self.theme_selector.is_some()
            || self.effort_selector.is_some()
            || self.command_selector.is_some()
            || self.login_modal.is_some()
            || self.popup.is_some()
    }

    /// Answer a click inside the transcript. The live panels ride at its bottom,
    /// so their rows are hit-tested first — they are the specific targets; a tool
    /// block is the general one.
    fn click_transcript(&mut self, col: u16, row: u16) {
        // A full-page modal covers the transcript: a click in it belongs to the
        // page, never to the blocks it is hiding.
        if self.modal_owns_page() {
            return;
        }
        if let Some(hit) = self
            .row_hits
            .iter()
            .find(|(r, _)| r.contains(col, row))
            .map(|(_, hit)| hit.clone())
        {
            match hit {
                // Switch the view to that agent: the transcript, the scroll
                // position and the input all follow it. Main is the first row,
                // so it is always the way back.
                crate::ui::RowHit::Agent(id) => self.focus_pane(id),
                crate::ui::RowHit::ToggleDoneTodos => {
                    self.show_done_todos = !self.show_done_todos;
                }
                crate::ui::RowHit::ToggleAllTodos => {
                    self.show_all_todos = !self.show_all_todos;
                }
                crate::ui::RowHit::ShowGoal => {
                    // The panel's row and a bare `/goal` are one implementation.
                    let mut host = commands::TuiHost {
                        app: self,
                        from_hub: false,
                        hub_error: None,
                    };
                    hrdr_app::CommandHost::show_goal(&mut host);
                }
                crate::ui::RowHit::Background(id, owner) => {
                    // The row and `/background <id>` are one implementation.
                    self.open_background_detail_for(id, owner, false);
                }
                crate::ui::RowHit::BackgroundList => {
                    // The `… N more` row opens the full list, like the count.
                    self.background_cmd("");
                }
            }
            return;
        }
        self.toggle_tool_at(col, row);
    }

    /// Toggle the expansion of the tool block under `(col, row)`, if a click
    /// landed on one. A click anywhere on a tool group (its summary header or
    /// any of its rendered calls) toggles the whole group; a click on a
    /// described shell call toggles its raw command; a click on a folded
    /// thinking summary opens (or closes) that one thought.
    fn toggle_tool_at(&mut self, col: u16, row: u16) {
        let rect = self
            .tool_hits
            .iter()
            .find(|(r, _)| r.contains(col, row))
            .copied();
        let Some((rect, hit)) = rect else { return };
        let transcript = self.panes.active_transcript();
        let Some(entry) = transcript.get(hit) else {
            return;
        };
        // A hidden thought's summary toggles its own expansion, keyed by the
        // entry's ID (its content hash moves as the text streams, which would
        // un-key an open thought mid-stream).
        if let EntryKind::Reasoning { .. } = &entry.kind {
            let id = entry.id();
            self.toggle_open_entry(id, hit, rect.y);
            return;
        }
        // A described shell call folds its raw command behind its row: a click
        // on the call opens or closes that command in place. The group summary
        // still toggles the whole group.
        let described_shell = matches!(
            &entry.kind,
            EntryKind::Tool { name, args, .. }
                if name == "shell"
                    && !hrdr_app::tool_display(name, args, self.unix_style_paths())
                        .headline
                        .is_empty()
        );
        if described_shell {
            let summary_rect = crate::ui::tool_group_head(transcript, hit).and_then(|head| {
                self.tool_hits
                    .iter()
                    .find(|(_, i)| *i == head)
                    .map(|(r, _)| *r)
            });
            if summary_rect != Some(rect) {
                let id = entry.id();
                self.toggle_open_entry(id, hit, rect.y);
                return;
            }
        }
        // One expansion level: any click on a grouped tool — the summary
        // header or one of its rendered calls — folds or fans out the whole
        // group, keyed by the group head's entry — not its tool-call id, which a
        // backend numbering ids per request (llama.cpp's `call_0`, …) reuses
        // every turn.
        let Some(head) = crate::ui::tool_group_head(transcript, hit) else {
            return;
        };
        let Some(id) = transcript.get(head).map(Entry::id) else {
            return;
        };
        // `pending_scroll_row` is the screen row the pinned chunk's TOP lands
        // on (`draw_chunks`' `entry_pin`), so it must be the group summary's
        // top row — not a clicked child call's row below it. Pinning to a
        // child row slides the whole view down by that gap when collapsing
        // while scrolled up. The summary's rect is the first `tool_hits` entry
        // keyed by `head` (this frame's layout — the same one that produced
        // the click).
        let summary_top = self
            .tool_hits
            .iter()
            .find(|(_, i)| *i == head)
            .map(|(r, _)| r.y);
        let pane = self.panes.active();
        let removed = self
            .tool_groups
            .get_mut(&pane)
            .is_some_and(|groups| groups.remove(&id));
        if removed {
            if self
                .tool_groups
                .get(&pane)
                .is_some_and(|groups| groups.is_empty())
            {
                self.tool_groups.remove(&pane);
            }
        } else {
            self.tool_groups.entry(pane).or_default().insert(id);
        }
        self.invalidate_transcript_view();
        // Hold the chunk steady on the screen row it is on now: the group's
        // height is about to change, and its chunk top is `head`.
        self.pending_scroll_entry = Some(head);
        self.pending_scroll_row = Some(summary_top.unwrap_or(rect.y));
    }

    /// Toggle the folded detail of the entry at transcript index `idx`, holding
    /// its block on screen row `row` so the viewport stays put while its height
    /// changes.
    fn toggle_open_entry(&mut self, id: EntryId, idx: usize, row: u16) {
        self.pending_scroll_entry = Some(idx);
        self.pending_scroll_row = Some(row);
        if !self.open_entries.remove(&id) {
            self.open_entries.insert(id);
        }
        self.invalidate_transcript_view();
    }

    /// The screen rect of the pane a mouse selection is anchored in — the band
    /// its drag head clamps to and its copied rows are read over. Published
    /// during draw, exactly like the rects themselves.
    pub(crate) fn area_rect(&self, area: SelectionArea) -> HitRect {
        match area {
            SelectionArea::Transcript => self.transcript_rect,
            SelectionArea::Input => self.input_rect,
            SelectionArea::Status => self.status_rect,
        }
    }

    /// The selection as an ordered `(start, end)` pair of screen cells, reading
    /// order (top-left first). `None` when nothing is selected.
    pub(crate) fn selection_span(&self) -> Option<((u16, u16), (u16, u16))> {
        let sel = self.selection?;
        let (a, b) = (sel.anchor, sel.head);
        // Compare row-major: a selection flows through the ends of the rows it
        // crosses, like a terminal's own, not as a rectangular block.
        Some(if (a.1, a.0) <= (b.1, b.0) {
            (a, b)
        } else {
            (b, a)
        })
    }

    /// Put the text under the finished selection on the clipboard, and say so in
    /// a toast — the transcript belongs to the conversation, so copy feedback
    /// goes to the toast stack rather than pushing a notice into it.
    pub(crate) fn copy_selection(&mut self, text: &str) {
        let text = text.trim_end_matches('\n');
        if text.trim().is_empty() {
            return;
        }
        let lines = text.lines().count();
        let plural = if lines == 1 { "" } else { "s" };
        match hrdr_app::clipboard_copy(&mut self.clipboard, text) {
            hrdr_app::ClipboardWrite::Copied => {
                self.toasts
                    .info(format!("copied {lines} line{plural} to clipboard"));
            }
            hrdr_app::ClipboardWrite::Failed => {
                self.toasts.error("clipboard write failed");
            }
            hrdr_app::ClipboardWrite::Unavailable => {
                self.toasts.warn("clipboard unavailable");
            }
        }
    }

    /// Whether the input pane should render masked (every char hidden) —
    /// while the `/login` wizard is waiting for the actual API key. The real
    /// value stays in the editor buffer untouched (`/login` reads it via
    /// `self.editor.content()` as usual); only the on-screen rendering
    /// changes, so the key isn't fully visible on screen as it's typed.
    /// Show a transient status toast: a command's output, a usage hint, a busy
    /// guard, a reload notice. These are chrome — regenerated on demand and
    /// never persisted, and they no longer live in the transcript at all: the
    /// toast stack is the transcript's `::Notice` replacement (see
    /// [`hrdr_app::EntryKind::Notice`]).
    ///
    /// Content that belongs to the conversation's history — a turn's error, a
    /// cancel, a compaction result, an agent warning — pushes `Entry::system`
    /// directly instead.
    pub(crate) fn system(&mut self, msg: impl Into<String>) {
        self.toasts.info(msg.into());
    }

    /// Run `f` with the locked agent, returning its result — or `None` if a turn
    /// currently holds the lock. For fire-and-forget mutations (ignore the
    /// `None`) or optional reads.
    fn with_agent<T>(&self, f: impl FnOnce(&mut Agent) -> T) -> Option<T> {
        self.agent.try_lock().ok().map(|mut a| f(&mut a))
    }

    /// Like [`Self::with_agent`], but emits the standard "busy" system line when
    /// the agent is locked, so callers can `let Some(x) = …_or_busy(…) else {
    /// return; }`.
    /// The main agent's transcript — the session's conversation, and the very one
    /// its state persists. (Tests reach for this; the app goes through `panes`.)
    #[cfg(test)]
    pub(crate) fn transcript(&self) -> &Vec<Entry> {
        self.panes.main().transcript()
    }

    /// Mutable access to the main agent's transcript.
    #[cfg(test)]
    pub(crate) fn transcript_mut(&mut self) -> &mut Vec<Entry> {
        self.panes.main_mut().transcript_mut()
    }

    /// Whether the session's agent has a turn in flight.
    ///
    /// Read from the agent, not remembered here: the agent is the one that knows,
    /// and every other agent's `running` already came from the registry. A copy in
    /// the frontend is a copy that can be wrong.
    pub(crate) fn running(&self) -> bool {
        self.registry.is_running(hrdr_agent::MAIN_KEY)
    }

    /// Drop both double-press arms (quit, interrupt): any input that isn't the
    /// armed key itself breaks the sequence.
    fn disarm(&mut self) {
        self.quit_armed = false;
        self.cancel_armed = false;
    }

    /// Whether the tracked `!command` is still running.
    ///
    /// Asked of the shared background registry, not kept here: a finished
    /// command keeps its entry for `/background`, so the slot being taken says
    /// nothing about whether the command still is.
    fn user_command_running(&self) -> bool {
        let Some(shell) = &self.user_shell else {
            return false;
        };
        self.background_tasks
            .lock()
            .map(|tasks| {
                tasks
                    .iter()
                    .any(|t| t.id == shell.bg_id && !t.done && !t.cancelled)
            })
            .unwrap_or(false)
    }

    /// Whether anything the user can interrupt is in flight: a running turn, or
    /// a user `!command` (a detached command can run alongside a turn, so this
    /// can mean either or both).
    pub(crate) fn in_flight(&self) -> bool {
        self.running() || self.user_command_running()
    }

    /// Whether this instance is actively running a turn, compaction, `!command`,
    /// session save, sub-agent, or background task — used to defer the
    /// background retention sweep until the session is quiet.
    pub(crate) fn is_retention_busy(&self) -> bool {
        if self.turn_handle.is_some()
            || self.user_command_running()
            || self.save_in_flight
            || self.queued_commands() > 0
        {
            return true;
        }
        let any_agent_busy = self.registry.with(|entries| {
            entries
                .iter()
                .any(|e| e.running || e.compacting || (!e.owns_session() && !e.done))
        });
        if any_agent_busy {
            return true;
        }
        if hrdr_app::running_count_across(&self.background_task_sources()) > 0 {
            return true;
        }
        self.background_tasks
            .lock()
            .map(|tasks| tasks.iter().any(|t| !t.done && !t.cancelled))
            .unwrap_or(false)
    }

    /// Whether a turn is in flight on any pane — the main agent's, or a
    /// sub-agent still working under an idle main.
    ///
    /// Shared by the spinner and the status-line command's interval ticker: a
    /// delegated sub-agent is exactly when a renderer that animates wants to keep
    /// re-running, and the two must not disagree about whether anything is busy.
    fn any_pane_running(&self) -> bool {
        self.panes.main().status == hrdr_app::PaneStatus::Running
            || self
                .panes
                .subs()
                .iter()
                .any(|p| p.status == hrdr_app::PaneStatus::Running)
    }

    /// Whether any animated element is on screen: the inference loader (the
    /// visible pane's model is generating, or the agent is compacting), a turn
    /// in flight on any pane (running tool blocks, streaming reasoning, and the
    /// agent switcher's running rows), a running `!command` (its open tool
    /// block), an in-progress todo row, a running detached `shell` command
    /// (its live panel row and the status count), a finished background entry
    /// that has not been delivered yet, or logo glyphs in the last viewport.
    /// The run loop polls its ticker only while this is true.
    pub(crate) fn spinner_live(&self) -> bool {
        if self.logo_visible {
            return true;
        }
        if self.auto_resume_in_flight && self.panes.active().is_main() {
            return true;
        }
        let pane = self.panes.active_pane();
        // The loader on the visible pane — the one animated element that can be
        // live while the registry reports nothing running: a `/compact` on an
        // idle agent is not a turn.
        if pane.compacting || pane.turn.inferring() {
            return true;
        }
        // A turn in flight on any pane — the visible transcript's running tool
        // blocks and streaming reasoning, and a running row in the switcher (a
        // delegated sub-agent still working under an idle main).
        if self.any_pane_running() {
            return true;
        }
        // The todo panel's in-progress row.
        if pane
            .todos
            .lock()
            .map(|todos| todos.iter().any(|t| t.status == "in_progress"))
            .unwrap_or(false)
        {
            return true;
        }
        // A detached command still running anywhere in the session (main or any
        // sub-agent) paints an animated row, the status count, and any open
        // live `/background` popup. And a row whose report is still owed keeps
        // the ticker armed even with nothing running — a steered continuation
        // clears `done` while an earlier answer is unread, so `done` alone
        // would disarm it. The wake is what runs
        // [`Self::maybe_deliver_background`], and without it a completion
        // landing between the draw and the select would sit there until the
        // next keypress.
        if hrdr_app::running_count_across(&self.background_task_sources()) > 0 {
            return true;
        }
        self.background_tasks
            .lock()
            .map(|tasks| {
                tasks.iter().any(|task| {
                    hrdr_app::is_running_command(task) || hrdr_tools::report_is_owed(task)
                })
            })
            .unwrap_or(false)
    }

    /// Snapshot every live agent's background-task registry in this session
    /// (main agent first, followed by live delegated sub-agents). Always
    /// includes `self.background_tasks` even if the main agent was not yet
    /// attached to the registry (e.g. in isolated tests).
    pub(crate) fn background_task_sources(&self) -> Vec<hrdr_app::BackgroundSource> {
        let mut sources = self.registry.background_task_sources();
        if !sources
            .iter()
            .any(|(_, reg)| Arc::ptr_eq(reg, &self.background_tasks))
        {
            sources.insert(0, (None, Arc::clone(&self.background_tasks)));
        }
        sources
    }

    /// Refresh an open live background popup (`BackgroundDetail` or
    /// `BackgroundList`) from the session's background-task registries before
    /// rendering, without holding any registry lock during draw and without
    /// resetting the user's scroll position.
    pub(crate) fn refresh_live_popup(&mut self) {
        let Some(kind) = self.popup.as_ref().map(|p| p.kind.clone()) else {
            return;
        };
        match kind {
            PopupKind::BackgroundDetail { id, owner, .. } => {
                let sources = self.background_task_sources();
                if let Some(entry) =
                    hrdr_app::background_command_across(&sources, id, Some(owner.as_deref()))
                    && let Some(popup) = &mut self.popup
                {
                    popup.text = hrdr_app::background_detail_text_with_owner(
                        &entry.task,
                        entry.owner.as_deref(),
                    );
                }
            }
            PopupKind::BackgroundList { selected, items } => {
                let prev = items.get(selected).cloned();
                let sources = self.background_task_sources();
                let entries = hrdr_app::command_tasks_across(&sources);
                let new_items: Vec<(u64, Option<String>)> = entries
                    .iter()
                    .map(|e| (e.task.id, e.owner.clone()))
                    .collect();
                let new_selected = prev
                    .and_then(|target| new_items.iter().position(|item| item == &target))
                    .unwrap_or_else(|| selected.min(new_items.len().saturating_sub(1)));
                let text = hrdr_app::background_list_text_entries(&entries);
                if let Some(popup) = &mut self.popup {
                    popup.text = text;
                    popup.kind = PopupKind::BackgroundList {
                        selected: new_selected,
                        items: new_items,
                    };
                }
            }
            PopupKind::Notice | PopupKind::Usage => {}
        }
    }

    /// How many detached `shell` commands are still running across the whole
    /// session — what the status bar counts. Sub-agents and crons are not
    /// counted: they have rows of their own, and this number is the way into
    /// the command list. The predicate is [`hrdr_app::running_count_across`] so
    /// the count and the panel cannot disagree.
    pub(crate) fn running_background_commands(&self) -> usize {
        hrdr_app::running_count_across(&self.background_task_sources())
    }

    /// Invalidate the memoized completion set: any site that mutates what
    /// [`Self::active_completions`] reads — `commands`, `skills`, the sub-agent
    /// names, or the `@file` index — must bump this, or a stale popup survives
    /// the change.
    fn bump_completion_generation(&mut self) {
        self.completion_generation += 1;
    }

    /// Re-discover the project's commands and skills for `cwd` and invalidate the
    /// completion cache. Every site that moves the agent to a new directory (or
    /// reloads discovery) goes through this, so `:command` and `:skill`
    /// completion never serves a stale set — the callers are `cwd_changed`,
    /// `apply_cwd` and `reload_cmd`.
    fn rediscover(&mut self, cwd: &std::path::Path) {
        self.extensions_generation = self.extensions_generation.wrapping_add(1);
        self.commands = hrdr_app::discover_commands(cwd, self.project_instructions);
        self.skills = hrdr_app::discover_skills(cwd, self.project_instructions);
        self.completion_cache = None;
        self.bump_completion_generation();
    }

    /// Discover `:command` templates and `SKILL.md` bundles for the current
    /// working directory on a background blocking task, delivering the result
    /// via [`TurnMsg::ExtensionsDiscovered`].
    pub(crate) fn spawn_discover_extensions(&mut self) {
        self.extensions_generation = self.extensions_generation.wrapping_add(1);
        let generation = self.extensions_generation;
        let cwd = self.dir_cwd.clone();
        let project_instructions = self.project_instructions;
        let tx = self.tx.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let discovered = tokio::task::spawn_blocking(move || {
                    let commands = hrdr_app::discover_commands(&cwd, project_instructions);
                    let skills = hrdr_app::discover_skills(&cwd, project_instructions);
                    (commands, skills)
                })
                .await;
                if let Ok((commands, skills)) = discovered {
                    let _ = tx
                        .send(TurnMsg::ExtensionsDiscovered {
                            generation,
                            commands,
                            skills,
                        })
                        .await;
                }
            });
        } else {
            self.commands = hrdr_app::discover_commands(&cwd, project_instructions);
            self.skills = hrdr_app::discover_skills(&cwd, project_instructions);
            self.completion_cache = None;
            self.bump_completion_generation();
        }
    }

    /// Interrupt whatever [`Self::in_flight`] reports, and say whether there was
    /// anything to interrupt. The one cancel path behind both Esc and Ctrl+C.
    fn cancel_in_flight(&mut self) -> bool {
        if self.running() {
            self.cancel_turn();
        } else if self.user_command_running() {
            self.cancel_user_shell();
        } else {
            return false;
        }
        true
    }

    /// Whether the session's agent is summarizing its own context.
    pub(crate) fn compacting(&self) -> bool {
        self.registry.is_compacting(hrdr_agent::MAIN_KEY)
    }

    /// What the user has said to the session's agent that has not reached it yet.
    /// (The renderer reads the *active* pane's queue; this is main's, for tests.)
    #[cfg(test)]
    pub(crate) fn pending(&self) -> Vec<String> {
        self.registry.pending(hrdr_agent::MAIN_KEY)
    }

    /// The main agent's state: its name, model, endpoint, history, transcript and
    /// token counters — and the payload the session file stores.
    ///
    /// It lives on the main *pane*, because it is the main agent's state and every
    /// agent has one. The status bar reads whichever pane is active
    /// ([`hrdr_app::PaneSet::active_pane`]); this is simply the main one by name.
    pub(crate) fn state(&self) -> &hrdr_app::SessionState {
        self.panes.main().state()
    }

    pub(crate) fn state_mut(&mut self) -> &mut hrdr_app::SessionState {
        self.panes.main_mut().state_mut()
    }

    /// Look up the durable pointer for a sub-agent run by its `(transcript_dir,
    /// transcript_stem)` identity across both live-recorded runs and the
    /// session's saved list.
    fn find_persisted_subagent_run(
        &self,
        dir: &std::path::Path,
        stem: &str,
    ) -> Option<hrdr_agent::PersistedSubagentRun> {
        self.registry
            .subagent_runs()
            .into_iter()
            .chain(self.state().subagent_runs.iter().cloned())
            .find(|r| r.transcript_dir == dir && r.transcript_stem == stem)
    }

    /// Reconcile the pane list against the agent's live sub-agents, and refresh
    /// the main pane's row. Called each frame: `sync` is also what *pins* the pane
    /// being viewed, which is the only thing keeping the agent from releasing it.
    ///
    /// When the sub-agent currently on screen is released explicitly (e.g. via
    /// `task_release`), its live entry is gone from the registry; if it has a
    /// durable run pointer, fall back to the view-only restored-row path so the
    /// visible transcript stays open instead of vanishing mid-read.
    pub(crate) fn sync_panes(&mut self) {
        self.panes_synced = true;
        // The registry drives every pane's status, main included — so tell it
        // whether the session's agent is working.
        let running = self.running();
        self.registry
            .update(hrdr_agent::MAIN_KEY, |e| e.running = running);
        let prev_active = self.panes.active();

        let mut fallback_target: Option<(hrdr_app::PaneId, hrdr_app::PaneView)> = None;
        if !prev_active.is_main() {
            let still_present = self
                .registry
                .with(|entries| entries.iter().any(|e| e.key == prev_active.key()));
            if !still_present
                && let Some((key, dir, stem)) = self.active_subagent_identity.as_ref()
                && *key == prev_active.key()
            {
                let existing_restored = self.registry.with(|entries| {
                    entries
                        .iter()
                        .find(|e| {
                            e.is_view_only_restored()
                                && e.transcript_dir.as_deref() == Some(dir.as_path())
                                && e.transcript_stem.as_deref() == Some(stem.as_str())
                        })
                        .map(|e| e.key)
                });
                let restored_key = existing_restored.or_else(|| {
                    let run = self.find_persisted_subagent_run(dir, stem)?;
                    let fallback_transcript = self.panes.active_pane().transcript().clone();
                    let fallback_usage = self.panes.active_pane().state().usage.clone();
                    let (history, usage) = match run.load(self.unix_style_paths()) {
                        Ok(Some(saved)) => (saved.state.transcript, saved.state.usage),
                        _ => (fallback_transcript, fallback_usage),
                    };
                    self.registry.register_restored_run(run, history, usage)
                });
                if let Some(restored_key) = restored_key {
                    let view = hrdr_app::PaneView {
                        scroll: self.scroll_offset,
                        draft: self.editor.content(),
                    };
                    fallback_target = Some((hrdr_app::PaneId(restored_key), view));
                }
            }
        }

        self.sync_pane_records();

        if let Some((restored_id, view)) = fallback_target {
            self.panes.focus(restored_id);
            self.scroll_offset = view.scroll;
            self.editor.set_content(&view.draft);
            self.panes.active_pane_mut().view = view;
            self.sync_pane_records();
            self.clear_transcript_hits();
            crate::ui::clear_transcript_cache();
        } else if self.panes.active() != prev_active {
            self.clear_transcript_hits();
        }

        let active = self.panes.active();
        self.active_subagent_identity = if active.is_main() {
            None
        } else {
            self.registry.with(|entries| {
                entries
                    .iter()
                    .find(|e| e.key == active.key())
                    .and_then(|e| {
                        if e.is_view_only_restored() {
                            return None;
                        }
                        Some((e.key, e.transcript_dir.clone()?, e.transcript_stem.clone()?))
                    })
            })
        };
    }

    /// Replay every agent's new events into its pane, and show the sub-agents'
    /// tool calls to the file watcher, so a change one of them makes is put
    /// down to it and shown in its pane rather than the session's.
    ///
    /// The session agent's own calls reach the watcher in [`Self::apply_event`],
    /// as its turn streams them; observing them here as well would count each
    /// twice. A sub-agent that is no longer running has no call in flight, so
    /// any it left open (a cancelled run) are forgotten.
    fn sync_pane_records(&mut self) {
        let mut changes = Vec::new();
        let file_watch = &mut self.file_watch;
        self.panes
            .sync_observing(&self.registry, |pane, ev, recorded_at| {
                if !pane.is_main() {
                    changes.extend(track_watched_tool_event(file_watch, pane, ev, recorded_at));
                }
            });
        let panes = &self.panes;
        changes.extend(self.file_watch.forget_tool_calls_unless(|pane| {
            pane.is_main()
                || panes
                    .subs()
                    .iter()
                    .any(|p| p.id == pane && p.status == hrdr_app::PaneStatus::Running)
        }));
        self.emit_watched_file_changes(changes);
    }

    /// Close the file watcher's turn as the session agent's turn ends, flushing
    /// what it still holds.
    pub(crate) fn end_watched_turn(&mut self) {
        // The same catch-up as `flush_due_file_watch`: a sub-agent call that
        // started since the last sync must be known before the flush puts its
        // writes down to the turn.
        self.sync_panes();
        let watched = self.file_watch.end_turn();
        self.emit_watched_file_changes(watched);
    }

    /// Send `input` to the sub-agent whose pane is on screen.
    ///
    /// The routing rule — steer a turn in flight, steer a finished run that is
    /// still retained, refuse one that has been released — is not the TUI's to
    /// own: it is the same for any agent driven by anything, so it lives in
    /// `AgentRegistry::send_prompt`. All the frontend does here is show what was
    /// said, and say where the events should be surfaced.
    ///
    /// The rule it gets is the one `session_message` gets: **a sub-agent that has
    /// finished is steerable until its retention window closes**, because the run
    /// that holds its context is still waiting for one more prompt. After that the
    /// run is released and the message is refused — the pane is then reading a run
    /// whose agent is gone.
    ///
    /// Nothing delivered means nothing lost: the composer gets its text and its
    /// attachments back, so a refused message can be redirected or edited rather
    /// than vanishing with the keystroke.
    fn send_to_subagent(&mut self, key: u64, input: String) {
        // A run restored from a saved session is a view of its history, not an
        // agent: there is nothing to steer and no turn to start. Refuse before the
        // message is built, and hand the composer back whole.
        if self.registry.restored(key) {
            let attachments = std::mem::take(&mut self.pending_attachments);
            self.restore_composer(&input, attachments);
            let msg = match self.registry.restored_rebuild_error(key) {
                Some(reason) => format!("this is a restored transcript — view-only: {reason}"),
                None => hrdr_app::VIEW_ONLY_PANE_MSG.to_string(),
            };
            self.system(msg);
            return;
        }
        // Expanded with the main agent's cwd/names, but delivered to the
        // sub-agent — so no `@file` read-state marking on this handle. The
        // composer's pasted images go wherever the message goes, which on this
        // pane is the sub-agent.
        let mut out = hrdr_app::prepare_outgoing_relayed(
            &self.agent,
            &input,
            self.project_instructions,
            self.unix_style_paths(),
        );
        // Taken off the composer, but kept in hand until delivery is settled: an
        // `Attachment`'s bytes live behind an `Arc`, so the copy costs a pointer,
        // and it is what lets a refused message go back whole.
        let pending = std::mem::take(&mut self.pending_attachments);
        out.attach(pending.clone());
        let carried = out.attachments().to_vec();
        let steer = out.into_steer(input.clone());
        // What was said and everything that comes back is recorded on the agent's
        // own entry; the pane is rebuilt from that record by `sync_panes`. Nothing
        // is folded into the transcript here — doing it in both places would show
        // every message twice.
        let delivered = self
            .registry
            .send_prompt(key, hrdr_agent::Envelope::user(steer));
        self.sync_panes();
        match delivered {
            // It is the sub-agent's message now, so the transcript says what it
            // carried — after the send, because a row naming an image the agent
            // never received would be a claim about state that is not true.
            Some(hrdr_agent::PromptDelivery::Delivered) => {
                self.note_attachments(&carried);
            }
            // The message alone is over the queue's whole budget: no drain can
            // make room for it, so the composer gets it back to be shortened.
            Some(hrdr_agent::PromptDelivery::TooLarge) => {
                self.restore_composer(&input, pending);
                self.system(
                    "that message is too large for the sub-agent's queue — it cannot be delivered \
                     even when the queue is empty, so shorten it or split it into several messages"
                        .to_string(),
                );
            }
            // The run is live but its queue is at its bound: nothing was
            // delivered and no turn was started, so the composer gets the whole
            // message back instead of a refusal about a run that is gone.
            Some(hrdr_agent::PromptDelivery::QueueFull) => {
                self.restore_composer(&input, pending);
                self.system(
                    "that sub-agent's queue is full — the message was not queued. Send it again \
                     once its turn has drained what is already waiting"
                        .to_string(),
                );
            }
            // Finished, and no longer retained (its window closed, or a cancel
            // took it): the run that held the context is gone, so there is nothing
            // to steer. Which of the two it was decides what to say about the
            // report — a run cancelled mid-turn had none delivered. Read off the
            // entry, which outlives the prune the row does not.
            Some(hrdr_agent::PromptDelivery::Declined) => {
                self.restore_composer(&input, pending);
                let cancelled = self.registry.with(|entries| {
                    entries
                        .iter()
                        .find(|e| e.key == key)
                        .is_some_and(|e| e.retention.cancelled)
                });
                if cancelled {
                    self.system(
                        "that sub-agent's run was cancelled and is no longer retained — its \
                         report was discarded, so there is nothing to steer. Send it to the \
                         main agent instead"
                            .to_string(),
                    );
                } else {
                    // Not every refusal is a window closing: a run whose turn failed
                    // settled with no wait left behind it, and a window it was never
                    // steerable in explains nothing. The end — and the window it
                    // quotes, when one closed the run — comes from one read, so this
                    // toast and `session_message`'s refusal cannot name different ends for
                    // the same state.
                    match self.registry.decline_reason(key) {
                        Some(hrdr_agent::DeclineReason::NothingWaiting) => self.system(
                            "that sub-agent has finished with nothing left to steer: its turn \
                             failed, or a cancel took the wait it had, so no further prompt can \
                             reach it. Send it to the main agent instead"
                                .to_string(),
                        ),
                        Some(hrdr_agent::DeclineReason::WindowClosed(window)) => {
                            self.system(format!(
                                "that sub-agent has finished and been released — a finished \
                                 sub-agent is steerable only for its retention window ({window}) \
                                 after its report. Send it to the main agent instead"
                            ))
                        }
                        Some(hrdr_agent::DeclineReason::NoWindow) => self.system(
                            "that sub-agent has finished and been released — a finished sub-agent \
                             is steerable only while its own turn is still waiting for a prompt. \
                             Send it to the main agent instead"
                                .to_string(),
                        ),
                        // Released between the refusal and this read: a prune won the
                        // race, so there is no state left to describe.
                        None => self.system(
                            "that sub-agent has finished and been released. Send it to the main \
                             agent instead"
                                .to_string(),
                        ),
                    }
                }
            }
            // Released while we were looking at it (finished, delivered, and the
            // prune or `task_release` won the race). If `sync_panes` above fell
            // back to a view-only restored pane, stay on it; otherwise fall back
            // to main *before* the draft goes back, since focusing a pane restores
            // that pane's own draft over whatever is in the box.
            None => {
                if !self.registry.restored(self.panes.active().key()) {
                    self.focus_pane(hrdr_app::PaneId::MAIN);
                }
                self.restore_composer(&input, pending);
                self.system("that sub-agent has finished and been released".to_string());
            }
        }
    }

    /// Put a message nothing accepted back where it was typed — its text and the
    /// attachments the composer was holding for it.
    ///
    /// Both undeliverable cases go through here so they cannot drift: a refused
    /// message costs the user the keystroke and nothing else, and an image that
    /// was never sent is still on the composer to send somewhere that will take
    /// it. (The composer was emptied when the message was built, so this is an
    /// assignment rather than an append.)
    fn restore_composer(&mut self, text: &str, attachments: Vec<hrdr_tools::Attachment>) {
        self.editor.set_content(text);
        self.pending_attachments = attachments;
    }

    /// Switch the view to `id`: the transcript, the reader's place in it, and the
    /// half-written message all follow.
    ///
    /// The place and the draft belong to the *conversation*, so they are stowed on
    /// the pane being left and restored from the one being entered — glance at the
    /// main agent and come back, and you are where you were with what you were
    /// typing still in the box.
    pub(crate) fn focus_pane(&mut self, id: hrdr_app::PaneId) {
        if self.panes.active() == id {
            return;
        }
        self.stow_view();
        self.panes.focus(id);
        let view = self.panes.active_pane().view.clone();
        self.scroll_offset = view.scroll;
        self.editor.set_content(&view.draft);
        // The pin follows the view: `sync` marks the newly active pane, so the
        // agent keeps it alive, and releases the one we just left.
        self.sync_panes();
        self.clear_transcript_hits();
        crate::ui::clear_transcript_cache();
    }

    /// The agent behind the pane on screen. `/compact` and anything else that acts
    /// on *a conversation* uses this, so it acts on the one you are looking at —
    /// the same rule as the input box. (Session-scoped commands still use the main
    /// agent: `self.agent`.)
    ///
    /// `None` when the pane has no agent behind it: a run **restored** from a
    /// saved session is view-only history. Callers refuse rather than act, and
    /// none may fall back to the session's agent — that is a different
    /// conversation.
    pub(crate) fn active_agent(&self) -> Option<Arc<tokio::sync::Mutex<Agent>>> {
        self.agent_for(self.panes.active())
    }

    /// The agent behind a given pane, when there is one.
    ///
    /// Every agent is in the registry, the session's own included, so this is one
    /// lookup with no pane-kind branch in it. A restored row has no `Agent` at all
    /// ([`hrdr_agent::AgentEntry::agent`] is `None`) and a released one is gone
    /// from the registry: both answer `None`, and the caller says so instead of
    /// substituting another conversation's agent.
    pub(crate) fn agent_for(&self, id: hrdr_app::PaneId) -> Option<Arc<tokio::sync::Mutex<Agent>>> {
        self.registry.handle(id.key()).map(|(a, _)| a)
    }

    /// The line a conversation-scoped action says when `id`'s pane has no agent
    /// behind it.
    ///
    /// Two things make a pane agentless, and they are different stories: a run
    /// **restored** from a saved session is history shown view-only, while a live
    /// agent can be released while it is being read (its work finished and was
    /// delivered, and the prune got there before the next sync dropped the pane).
    pub(crate) fn no_agent_notice_for(&self, id: hrdr_app::PaneId) -> String {
        if self.registry.restored(id.key()) {
            match self.registry.restored_rebuild_error(id.key()) {
                Some(reason) => format!("this is a restored transcript — view-only: {reason}"),
                None => hrdr_app::VIEW_ONLY_PANE_MSG.to_string(),
            }
        } else {
            "that agent has finished and been released, so there is nothing to act on".to_string()
        }
    }

    /// [`Self::no_agent_notice_for`] the pane on screen.
    pub(crate) fn no_agent_notice(&self) -> String {
        self.no_agent_notice_for(self.panes.active())
    }

    /// Repoint the **active** agent's chrome — the model/provider/endpoint/window
    /// the status bar shows for it.
    ///
    /// For the main agent that is the session's state, which is what gets saved.
    /// For a sub-agent it is its **registry entry**: the pane is rebuilt from the
    /// registry every frame ([`hrdr_app::PaneSet::sync`]), so a write only to the
    /// pane would be silently overwritten on the next draw. The registry is the
    /// agent's own record of what it is running on, so that is where it belongs.
    fn update_chrome(&mut self, id: hrdr_app::PaneId, f: impl FnOnce(&mut hrdr_app::SessionState)) {
        let key = id.key();
        let Some(pane) = self.panes.pane_mut(id) else {
            return; // released while we were switching it
        };
        let state = pane.state_mut();
        // Apply to the pane's state, then push the fields the registry owns back
        // onto the entry. The registry is what the pane is rebuilt from every
        // frame, main agent included — a pane-only write would be undone at the
        // next draw. All under the registry's lock, starting from the entry's
        // usage: the agent counts its own usage onto the entry
        // (`AgentRegistry::record`), and the pane's copy can be a frame behind it.
        let mut f = Some(f);
        self.registry.update(key, |entry| {
            state.usage = entry.usage.clone();
            if let Some(f) = f.take() {
                f(state);
            }
            entry.model = state.model.model().to_string();
            entry.provider = Some(state.model.provider().to_string());
            entry.base_url = state.base_url.clone();
            entry.usage = state.usage.clone();
        });
        // No entry: the pane is all there is to write to.
        if let Some(f) = f {
            f(state);
        }
    }

    fn update_active_chrome(&mut self, f: impl FnOnce(&mut hrdr_app::SessionState)) {
        self.update_chrome(self.panes.active(), f);
    }

    /// Record the context window a switched agent adopted against its pane (see
    /// [`TurnMsg::Identity`]).
    fn set_pane_context_window(&mut self, id: hrdr_app::PaneId, tokens: Option<u32>) {
        self.update_chrome(id, |s| s.usage.context_window = tokens);
    }

    /// What the agent being viewed is running on, as ONE value — read back out of
    /// the ONE value the pane's display state holds it in.
    pub(crate) fn active_model_ref(&self) -> hrdr_agent::ModelRef {
        self.panes.active_pane().model_ref().clone()
    }

    /// `/model` (and `/login`'s provider switch) set the identity of the agent
    /// being viewed — the same agent the input box talks to and `/compact`
    /// compacts. Provider and model land together: the display can no more show a
    /// mismatched pair than the agent can run one.
    pub(crate) fn set_active_model_ref(&mut self, reference: hrdr_agent::ModelRef) {
        self.update_active_chrome(|s| s.model = reference);
    }

    pub(crate) fn set_active_base_url(&mut self, url: String) {
        self.update_active_chrome(|s| s.base_url = url);
    }

    pub(crate) fn set_active_context_window(&mut self, tokens: Option<u32>) {
        self.update_active_chrome(|s| s.usage.context_window = tokens);
    }

    /// Stow the reader's place and their unsent draft on the pane they are leaving.
    fn stow_view(&mut self) {
        let scroll = self.scroll_offset;
        let draft = self.editor.content();
        let view = &mut self.panes.active_pane_mut().view;
        view.scroll = scroll;
        view.draft = draft;
    }

    /// Append a chrome entry (a stats row, a cancel/compaction message) to the
    /// main pane's transcript. Notices no longer pass through here — they go to
    /// the toast stack ([`Self::system`]) or an Esc-dismissible popup.
    fn push_entry(&mut self, e: Entry) {
        self.panes.main_mut().append_transcript(e);
        self.prune_scrollback();
    }

    /// Evict oldest entries from the transcript front when the scrollback cap
    /// is exceeded. The window of intro entries (the header banner + the
    /// welcome/config/project-docs notices — see `App::new`) is always kept
    /// so the user never loses the intro banner.
    fn prune_scrollback(&mut self) {
        if self.panes.main().transcript().len() <= self.scrollback {
            return;
        }
        // Count leading `Header`/`Notice` entries: they form the intro block
        // (`Entry::header()` + one or more `Entry::notice(...)`s) and should
        // never be evicted. Everything else past them is fair game.
        //
        // Regression: this counted leading `EntryKind::System` entries, but
        // the intro is Header + Notice — so `head` was always 0 and the
        // welcome banner was the very first thing evicted.
        let head = self
            .panes
            .main()
            .transcript()
            .iter()
            .take_while(|e| matches!(e.kind, EntryKind::Header | EntryKind::Notice(_)))
            .count();
        let excess = self
            .panes
            .main()
            .transcript()
            .len()
            .saturating_sub(self.scrollback);
        // Ensure we always keep at least `head` entries.
        let remove = excess.min(self.panes.main().transcript().len().saturating_sub(head));
        if remove == 0 {
            return;
        }
        // Drop the oldest non-head entries.
        let keep_start = head
            .saturating_add(remove)
            .min(self.panes.main().transcript().len());
        // Stable IDs keep surviving thoughts associated with their own rows.
        // Remove only expansion state for main-pane entries actually evicted;
        // another pane's open thought must survive main scrollback pruning.
        for entry in &self.panes.main().transcript()[head..keep_start] {
            self.open_entries.remove(&entry.id());
            if let Some(groups) = self.tool_groups.get_mut(&hrdr_app::PaneId::MAIN) {
                groups.remove(&entry.id());
            }
        }
        if self
            .tool_groups
            .get(&hrdr_app::PaneId::MAIN)
            .is_some_and(|groups| groups.is_empty())
        {
            self.tool_groups.remove(&hrdr_app::PaneId::MAIN);
        }
        self.panes.main_mut().prune_transcript(head..keep_start);
        if self.panes.active().is_main() {
            self.clear_transcript_hits();
        }

        // Prune the render cache: any key with an entry_idx that has shifted
        // is stale.  Easiest way: clear the whole thread-local transcript cache
        // once (cheap — it rebuilds lazily on the next frame).
        crate::ui::clear_transcript_cache();
    }

    #[cfg(test)]
    pub(crate) fn active_tool_groups_mut(&mut self) -> &mut std::collections::HashSet<EntryId> {
        self.tool_groups.entry(self.panes.active()).or_default()
    }

    pub(crate) fn active_tool_groups(&self) -> Option<&std::collections::HashSet<EntryId>> {
        self.tool_groups.get(&self.panes.active())
    }

    pub(crate) fn active_tool_group_is_open(&self, id: EntryId) -> bool {
        self.tool_groups
            .get(&self.panes.active())
            .is_some_and(|groups| groups.contains(&id))
    }

    /// The active pane's latest tool entry with provider call id `call_id` — what
    /// a test means by "this call", now that expansion is keyed by entry.
    #[cfg(test)]
    pub(crate) fn active_tool_entry(&self, call_id: &str) -> EntryId {
        self.panes
            .active_transcript()
            .iter()
            .rev()
            .find(|e| crate::ui::tool_call_id(&e.kind) == Some(call_id))
            .map(Entry::id)
            .unwrap_or_else(|| panic!("no tool call `{call_id}` in the active pane"))
    }

    /// Invalidate assembled transcript views after an expansion state change.
    pub(crate) fn invalidate_transcript_view(&mut self) {
        self.transcript_view_revision = self
            .transcript_view_revision
            .checked_add(1)
            .expect("transcript view revision overflow");
        crate::ui::clear_transcript_cache();
    }

    /// Drop cached click targets and any pending click scroll pin when the
    /// active transcript's indices are invalidated or swapped before the next draw.
    pub(super) fn clear_transcript_hits(&mut self) {
        self.tool_hits.clear();
        self.row_hits.clear();
        self.pending_scroll_entry = None;
        self.pending_scroll_row = None;
    }

    /// Clear the transcript.
    fn clear_transcript(&mut self) {
        self.panes.main_mut().clear_transcript();
        // A wholesale clear invalidates every index-based view state.
        self.tool_groups.clear();
        self.open_entries.clear();
        self.clear_transcript_hits();
        crate::ui::clear_transcript_cache();
    }

    /// The tools' current working directory: the agent's, or — while a turn
    /// holds the agent lock — the copy every cwd change keeps in `dir_cwd`. Not
    /// the process cwd: `/cwd` and resume move the tools without moving the
    /// process, so the `@file` index, a `!command`, a paste or a mid-turn save
    /// would otherwise land in the directory hrdr was started from.
    pub(crate) fn tools_cwd(&self) -> std::path::PathBuf {
        self.with_agent(|a| a.cwd())
            .unwrap_or_else(|| self.dir_cwd.clone())
    }

    /// Whether the session's **main** pane is jailed: its effective mode, or
    /// the config's effective mode only before the first pane sync. A framed
    /// sub-agent in a trusted session does not jail the session, and a config
    /// reload does not move a running agent's jail, so this is what the status
    /// line and the editor follow.
    pub(crate) fn session_jailed(&self) -> bool {
        if self.panes_synced {
            self.panes.main().sandbox == hrdr_tools::SandboxMode::Jail
        } else {
            hrdr_agent::effective_sandbox(self.cfg.sandbox, self.cfg.read_only)
                == hrdr_tools::SandboxMode::Jail
        }
    }

    /// Whether the **active** pane (the one being viewed) is jailed — its own
    /// effective mode, or the config's effective mode only before the first
    /// pane sync. The `/model` ACP probe is about that pane's confinement, not
    /// the session's main pane.
    pub(crate) fn active_pane_jailed(&self) -> bool {
        if self.panes_synced {
            self.panes.active_pane().sandbox == hrdr_tools::SandboxMode::Jail
        } else {
            hrdr_agent::effective_sandbox(self.cfg.sandbox, self.cfg.read_only)
                == hrdr_tools::SandboxMode::Jail
        }
    }

    /// [`Self::tools_cwd`] as the string a session is filed by.
    fn current_cwd(&self) -> String {
        self.tools_cwd().display().to_string()
    }

    /// Switch the tools' working directory: update the agent and the status bar.
    fn apply_cwd(&mut self, new: std::path::PathBuf) {
        self.with_agent(|a| a.set_cwd(new.clone()));
        self.apply_cwd_view(&new);
    }

    /// The status-bar half of a cwd change — what every directory switch has in
    /// common, whether the agent's cwd was set here or the agent itself reported
    /// a change (see [`TuiHost::cwd_changed`](crate::app::commands::TuiHost)).
    fn apply_cwd_view(&mut self, new: &std::path::Path) {
        self.cancel_pending_auto_resume();
        self.dir_cwd = new.to_path_buf();
        self.dir = display_dir_with_style(new, self.cfg.unix_style_paths);
        self.branch = git_branch(new);
        self.file_index_cwd = None; // force a rebuild for the new directory
        self.file_watch.set_root(new.to_path_buf());
        self.arm_file_watcher(new);
        self.rediscover(new);
        self.sync_hub_registration();
        self.run_deferred_startup_work();
    }

    pub(crate) fn unix_style_paths(&self) -> bool {
        self.cfg.unix_style_paths
    }

    /// Apply the live-changeable settings from a (config, ui-config) pair. Does
    /// NOT touch the model/provider/endpoint (those are session-scoped).
    fn apply_runtime_config(&mut self, cfg: &AgentConfig, ui: &hrdr_app::UiConfig) {
        // Re-layer explicit CLI UI flags onto the freshly loaded `UiConfig`
        // before applying any display or status-line setting, so a config edit
        // or `/reload` never silently replaces a launch flag.
        let mut ui = ui.clone();
        self.launch_overrides.ui.apply(&mut ui);
        self.theme = Theme::load(ui.theme.as_deref());
        self.dir = display_dir_with_style(&self.dir_cwd, cfg.unix_style_paths);
        self.file_watch.set_unix_style_paths(cfg.unix_style_paths);
        if self.cfg.unix_style_paths != cfg.unix_style_paths {
            self.completion_cache = None;
            if let Some(mut sel) = self.session_selector.take() {
                let filter = sel.filter.clone();
                let selected_path = sel.current().map(|meta| meta.path.clone());
                while !sel.filter.is_empty() {
                    sel.backspace();
                }
                let sessions = sel
                    .rows()
                    .cloned()
                    .map(|mut meta| {
                        if meta.error.is_some() {
                            match hrdr_app::SessionMeta::read_path(&meta.path, cfg.unix_style_paths)
                            {
                                Ok(refreshed) => return refreshed,
                                Err(err) => meta.error = Some(format!("{err:#}")),
                            }
                        }
                        meta
                    })
                    .collect();
                let mut sel = session_selector(sessions);
                for c in filter.chars() {
                    sel.push_char(c);
                }
                let selected = sel
                    .rows()
                    .position(|meta| Some(&meta.path) == selected_path.as_ref())
                    .unwrap_or(0);
                sel.selected = selected;
                self.session_selector = Some(sel);
                self.session_rows = None;
            }
            if let Some(sel) = &mut self.theme_selector {
                sel.replace_theme_choices(hrdr_app::theme_choices(cfg.unix_style_paths));
            }
            if let Some(sel) = &mut self.command_selector {
                sel.restyle_sources(cfg.unix_style_paths);
            }
        }
        crate::ui::clear_transcript_cache();
        // Effort and the compaction thresholds are the *agent's* — it publishes them
        // back into the chrome. Updating a frontend copy instead was how a reload
        // could move the context gauge while the agent kept its old behaviour.
        let (effort, auto_compact, reserved, auto_compact_size, unix_style_paths) = (
            cfg.effort.clone(),
            cfg.auto_compact,
            cfg.compaction_reserved,
            cfg.auto_compact_size,
            cfg.unix_style_paths,
        );
        let agent = self.agent.clone();
        tokio::spawn(async move {
            let mut a = agent.lock().await;
            a.set_effort(effort);
            a.set_auto_compact(auto_compact);
            a.set_compaction_reserved(reserved);
            a.set_auto_compact_size(auto_compact_size);
            a.set_unix_style_paths(unix_style_paths);
        });
        self.bell = ui.bell;
        self.thinking = ui.thinking;
        self.todo_ttl = ui.todo_ttl;
        self.todo_panel_max_items = (ui.todo_panel_max_items as usize).max(1);
        self.statusbar_mode = StatusBarMode::from_config(ui.statusbar.as_deref());
        self.statusbar_renderer = StatusBarRenderer::from_config(ui.statusbar_renderer.as_deref());
        // The glyph and colour decisions are resolved again on every reload, so
        // a `glyph_mode`/`color` edit takes effect without a restart.
        let glyphs = ui.glyphs();
        let color_depth = ui.color_depth();
        if glyphs != self.glyphs || color_depth != self.color_depth {
            // ratatui only repaints cells a widget changed, and the previous
            // frame's substitutions are not things a widget knows about: a wide
            // rune's trailing cell and a style the old depth painted would stay
            // on screen. The driver clears before the next frame instead.
            self.repaint = true;
        }
        self.glyphs = glyphs;
        self.color_depth = color_depth;
        // crossterm's gate is process-global and memoised, so a reload that flips
        // between `never` and a depth has to re-apply it: `never -> always` would
        // otherwise stay monochrome until a restart.
        crate::apply_color_policy(color_depth);
        self.hudr_overrides =
            crate::hudr_status::overrides(ui.hudr.as_ref(), self.glyphs, self.color_depth);
        // A reload can also mean hudr's own config file changed: drop the cached
        // render, so the next frame draws the config that is loaded now.
        self.hudr_bar.reset();
        self.status_line
            .reconfigure(ui.statusline_command.clone(), ui.statusline_interval_secs);
        self.icon_mode = icon_mode_for(&ui, self.glyphs);
        if let Some(t) = cfg.temperature {
            self.with_agent(|a| a.set_temperature(Some(t)));
        }
        // The save path reads the naming policy (and the rest) straight from
        // `self.cfg`, so a reload has to land here, not only in the caller.
        // The live sub-agent retention window is the ordinary purge setting too:
        // re-resolve it so the next settle, and the keep set the sweep is handed,
        // use the value the file now names. The retention worker keeps the policy
        // it captured at launch, so the sweep's own thresholds do not move here. A
        // wait already inside `await_steer` keeps the window it read when it
        // started, and a refusal reads this value only to tell the never-release
        // sentinel from an ordinary one for an entry that armed no wait.
        self.registry
            .set_retention_window(cfg.subagent_retention_window());
        // The finished-command window is resolved in the same place, and the
        // agent's `drain_background` reads it off this registry — so a reload
        // moves when a retained `/background` row is pruned, too. Nothing else
        // holds the value: the policy is read from the registry when the drain
        // runs.
        self.registry
            .set_command_retention_window(cfg.command_retention_window());
        self.cfg = cfg.clone();
    }

    /// Re-load config and apply it. On an invalid file, keep the current
    /// settings and warn instead of resetting.
    fn apply_config_reload(&mut self, manual: bool) {
        // Capture `(mtime, len)` BEFORE reading so a write that lands during or
        // right after the read leaves a newer stamp on disk and is never
        // swallowed by the dedup guard on the follow-up watcher ping.
        let (mtime, len) = current_config_stamp();
        match AgentConfig::reload_checked(self.cfg.unix_style_paths) {
            Ok(mut cfg) => {
                // A CLI flag is an explicit choice for this run: a config edit
                // reloads the file's values but must not replace one.
                self.launch_overrides.agent.apply(&mut cfg);
                // The trust gate's answer — and, when it jailed the session,
                // the jail it applied — belongs to this session, not the file:
                // a reload must not turn an untrusted directory trusted or
                // unjail the session.
                if !self.cfg.project_trusted {
                    cfg.apply_untrusted_jail();
                }
                self.apply_runtime_config(&cfg, &hrdr_app::UiConfig::load());
                self.cfg = cfg;
                self.acp_model_cache.clear();
                self.system(if manual {
                    hrdr_app::RELOAD_MANUAL_MSG.to_string()
                } else {
                    hrdr_app::reload_hot_message(self.unix_style_paths())
                });
            }
            Err(e) => self.system(hrdr_app::reload_invalid_message(&e)),
        }
        // Either way, record the pre-read stamp so this version stops
        // re-triggering while any concurrent write still triggers a reload.
        self.config_mtime = mtime;
        self.config_len = len;
    }

    /// Hot-reload: poll the config file's `(mtime, len)` stamp and apply
    /// changes when it's edited (manually or by another session).
    pub(crate) fn maybe_reload_config(&mut self) {
        if current_config_stamp() != (self.config_mtime, self.config_len) {
            self.apply_config_reload(false);
        }
    }

    /// Persist a single setting to the user config file, suppressing the
    /// resulting hot-reload (we already applied it in memory).
    fn persist_setting(&mut self, key: &str, value: hrdr_agent::ConfigValue) {
        match hrdr_agent::persist_setting(key, value, self.cfg.unix_style_paths) {
            Ok(_) => {
                let (mtime, len) = current_config_stamp();
                self.config_mtime = mtime;
                self.config_len = len;
            }
            Err(e) => self.system(format!("couldn't save '{key}' to config: {e}")),
        }
    }

    /// Remove a setting from the user config file (e.g. resetting the theme).
    fn unpersist_setting(&mut self, key: &str) {
        match hrdr_agent::remove_setting(key, self.cfg.unix_style_paths) {
            Ok(_) => {
                let (mtime, len) = current_config_stamp();
                self.config_mtime = mtime;
                self.config_len = len;
            }
            Err(e) => self.system(format!("couldn't update config: {e}")),
        }
    }

    /// Abort the in-flight agent task, returning queued human input to the
    /// composer and visibly discarding peers. Returns the number of peer
    /// messages removed from the mailbox. Cancel never starts the next turn.
    fn cancel_turn(&mut self) -> usize {
        self.cancel_model_turn(true).peer_count
    }

    /// The model-turn half of cancellation. `restore_queued` puts queued human
    /// prompts back into the composer (the local Esc/Ctrl+C path); when false,
    /// remote hub cancellation discards them without touching the local editor
    /// or pending attachments.
    fn cancel_model_turn(&mut self, restore_queued: bool) -> CancelOutcome {
        // Cancel is kill-only: a `Park` left behind by an interrupt must not
        // turn a later Esc-Esc into a detach.
        self.park_intent
            .store(hrdr_tools::ParkIntent::Kill.as_u8(), Ordering::Release);
        self.abort_in_flight_turn();
        self.settle_interrupted_turn();
        self.end_watched_turn();
        // If the user typed while the turn was running, those messages are still
        // in the steering queue. They are neither dropped nor sent: they go back
        // into the composer, where the user can edit, resend or clear them.
        //
        // Cancel must *stop*. Sending them straight into a fresh turn made Esc
        // start work instead of ending it — a runaway agent took two presses to
        // stop, and the second only worked if the queue happened to be empty.
        // Leaving them on the queue instead would have them ride out silently on
        // whatever turn came next, minutes later. The composer is the one place
        // they are visible and under the user's control.
        //
        // A queued command (`/compact`) is dropped with them: it was queued to run
        // after work the user has just stopped, and the composer has no place for
        // it among the messages.
        let dropped_commands = self.queued_commands();
        let pending = self.registry.drain_pending(hrdr_agent::MAIN_KEY);
        let peer_count = pending
            .iter()
            .filter(|envelope| envelope.from.is_peer())
            .count();
        if peer_count != 0 {
            self.push_entry(Entry::system(format!(
                "Discarded {peer_count} queued peer messages on cancellation."
            )));
        }
        if dropped_commands != 0 {
            self.push_entry(Entry::system(format!(
                "Dropped {dropped_commands} queued command(s) on cancellation."
            )));
        }
        // A harness note (`/goal <text>`'s) is not the user's to edit: it is
        // dropped with the cancelled turn, and the goal it announced stays set.
        let pending: Vec<String> = pending
            .into_iter()
            .filter(|envelope| {
                !envelope.from.is_peer() && envelope.from != hrdr_agent::Origin::System
            })
            .map(|envelope| envelope.body.display)
            .collect();
        let discarded = pending.len();
        if !restore_queued {
            self.push_entry(Entry::system(hrdr_app::cancel_message(discarded)));
            return CancelOutcome {
                peer_count,
                discarded,
                dropped_commands,
            };
        }
        if pending.is_empty() {
            self.push_entry(Entry::system(hrdr_app::cancel_message(0)));
            return CancelOutcome {
                peer_count,
                discarded,
                dropped_commands,
            };
        }
        let restored = pending.join("\n");
        let restored_lines = restored.lines().count();
        let typed = self.editor.content();
        let content = if typed.trim().is_empty() {
            restored
        } else {
            // Whatever they are typing now is the newer thought — it stays last.
            format!("{restored}\n{typed}")
        };
        self.editor.set_content(&content);
        self.push_entry(Entry::system(hrdr_app::cancel_message_restored(
            restored_lines,
        )));
        CancelOutcome {
            peer_count,
            discarded,
            dropped_commands,
        }
    }

    /// Ctrl+Enter: send what is typed, then deliver the focused agent's queued
    /// messages **now** instead of waiting for the turn in flight to reach its
    /// next round.
    ///
    /// The composer goes first and through `Enter`'s own path, so a message
    /// typed while a turn runs rides in the flush. The queue is never drained
    /// here: the turn is interrupted (a detachable tool call keeps running in
    /// the background, one that cannot detach is waited out) and the next turn
    /// is launched with the whole queue, so no message can be lost between the
    /// abort and the relaunch. Nothing queued is a no-op — an interrupt with
    /// nothing to deliver would only restart the turn — and so is a compaction,
    /// which holds the agent and is rewriting the conversation.
    ///
    /// A live sub-agent pane is the one exception: its turn is its delegated
    /// run, which is the thing that will *report back* to the main agent, so it
    /// is not interrupted. `Enter`'s delivery is all this chord does there; the
    /// message waits on that agent's own queue, which its turn loop drains at
    /// its next round.
    pub(crate) async fn interrupt_and_flush(&mut self) {
        let key = self.panes.active().key();
        // A compaction owns the agent and the conversation it is replacing;
        // there is no turn to interrupt and nothing safe to launch on top.
        if self.registry.is_compacting(key) {
            return;
        }
        // Whether there was a turn to interrupt *before* the composer goes in:
        // an idle submit starts its own turn, and that turn is not something to
        // interrupt a beat later.
        let was_running = self.running();
        // Enter's path, exactly: a steer while a turn runs, a normal submit
        // otherwise (and a command or `!command` still does what it always does).
        if !self.editor.content().trim().is_empty() {
            let input = self.editor.content();
            self.submit_input(input);
        }
        if key != hrdr_agent::MAIN_KEY {
            return;
        }
        if self.registry.pending_humans(key) == 0 {
            // Nothing is waiting: an interrupt would restart the turn with
            // nothing to add to it, so leave it alone.
            return;
        }
        if !was_running {
            // There was no turn to interrupt. A submit above started one that
            // drains the queue itself; with nothing submitted, the leftover
            // steer gets the turn it was waiting for.
            if !self.running() {
                self.launch_turn();
            }
            return;
        }
        // Set before the abort: the batch guard reads it as it drops.
        self.park_intent
            .store(hrdr_tools::ParkIntent::Park.as_u8(), Ordering::Release);
        self.flush_in_flight = true;
        self.abort_in_flight_turn();
        self.end_watched_turn();
        // Await the aborted turn before anything else. Its batch guard's `Drop`
        // is what takes the live calls out of the abort, and the next turn's
        // `run` stores `Kill` again at its start — a relaunch that raced the
        // drop would turn the park back into a kill.
        self.reap_cancelled_turn().await;
        // Calls that cannot detach keep running; wait them out rather than let
        // the next turn work on a tree one of them is still writing. Keep
        // draining any `ask` requests that arrive during the wait so a parked
        // `ask` call settles promptly instead of hanging the flush.
        let ask_arrived = Arc::clone(&self.ask_arrived);
        let park_waitouts = Arc::clone(&self.park_waitouts);
        loop {
            let notified = ask_arrived.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            self.drain_asks_cancelled();
            if park_waitouts.is_empty() {
                break;
            }
            tokio::select! {
                () = park_waitouts.wait() => {
                    self.drain_asks_cancelled();
                    if park_waitouts.is_empty() {
                        break;
                    }
                }
                () = &mut notified => {}
            }
        }
        // Only now, with the guard dropped and every call it took out of the
        // abort registered, can the settle tell those calls from the killed ones.
        self.settle_interrupted_turn();
        self.flush_in_flight = false;
        // The queue survived the abort untouched, and `run` drains it as this
        // turn's opener and steering messages.
        self.launch_turn();
    }

    /// Abort the turn task, leaving the steering queue untouched — the half
    /// [`Self::cancel_turn`] and [`Self::interrupt_and_flush`] share. They differ
    /// in the abort intent set beforehand, in what happens to what was queued,
    /// and in when they call [`Self::settle_interrupted_turn`]: a cancel at
    /// once, a flush only after the aborted turn is reaped.
    fn abort_in_flight_turn(&mut self) {
        let had_turn = self.turn_handle.is_some() || self.running();
        let was_compaction = self.turn_handle_is_compaction;
        self.turn_handle_is_compaction = false;
        if let Some(handle) = self.turn_handle.take() {
            handle.abort();
            // Keep the aborted handle so the quit path can await it (releasing
            // the agent lock) before the final save. In the stay-in-app cancel
            // case it's simply reaped by the next quit or overwritten by the
            // next turn — harmless either way.
            self.quit_reap = Some(handle);
        }
        self.registry.end_turn(hrdr_agent::MAIN_KEY);
        self.drain_asks_cancelled();
        // The turn never reached `Done`, so nothing has autosaved the visible
        // user message + whatever partial reply streamed in before the
        // cancel. Persist it now — the same best-effort save every other
        // checkpoint uses (skips if the agent lock is still busy; a later
        // save, or the one on quit, catches up).
        self.autosave();
        // If `autosave` skipped because the aborted task had not yet released
        // the agent mutex, make sure `turn_in_progress` is still cleared on
        // disk so a subsequent crash while idle never claims a restart mid-turn.
        self.clear_turn_in_progress();
        if had_turn && !was_compaction {
            // Local Esc/Ctrl+C, hub Cancel, quit and clear all land here; a
            // cancelled turn never reaches `Done`, so settle it on the hub now.
            // Compaction never emitted `TurnStart`, so its cancel only syncs
            // the Idle status (above) without an unmatched `TurnEnd`.
            self.notify_hub_turn_end(None);
        }
    }

    /// Settle whatever an aborted turn left open, except the tool calls it
    /// moved out of the turn and that are still running.
    ///
    /// A call in a background `Tool` entry that is not cancelled — parked, or
    /// waited out — keeps its block open: it is still running, and its block is
    /// settled with what it returned by the `ToolEnd` the agent records when it
    /// finishes. Such an entry exists only once the aborted turn's batch guard
    /// has dropped, which is why a flush calls this after reaping the turn.
    fn settle_interrupted_turn(&mut self) {
        // The calls the abort killed get their end recorded, so their blocks
        // settle in the jsonl too and the hub hears it; the calls it moved out
        // of the turn are not among them (`AgentRegistry::end_open_tools`).
        for ev in self
            .registry
            .end_open_tools(hrdr_agent::MAIN_KEY, INTERRUPTED_CALL_REASON)
        {
            self.forward_agent_event_to_hub(&ev);
        }
        let still_running: std::collections::HashSet<String> = self
            .background_tasks
            .lock()
            .map(|v| {
                v.iter()
                    .filter(|t| t.kind == hrdr_tools::BackgroundKind::Tool && !t.cancelled)
                    .filter_map(|t| t.tool_id.clone())
                    .collect()
            })
            .unwrap_or_default();
        // Settle whatever the cancelled turn left open. The turn was aborted
        // before `finish_tool_call` could emit a `ToolEnd` event, so those
        // entries keep `done: false` and spin forever; a thought is in the same
        // position, since only the next event closes a reasoning block and no
        // next event is coming.
        //
        // The thought is closed first, and by the reducer's own routine, because
        // these entries are the live ones the stream built: their timestamps are
        // real open times, so the block gets the duration it actually ran rather
        // than the placeholder a restored transcript has to settle for. (A
        // thought reading `Thought for 0s` after twelve seconds of thinking is
        // the exact bug that moved this measurement into the reducer.) Anything
        // it does not reach — a tool call, or a thought some frontend-pushed
        // entry has pushed off the tail — is then settled below.
        self.sync_panes();
        hrdr_agent::finish_open_reasoning(self.panes.main_mut().transcript_mut());
        hrdr_agent::settle_interrupted_entries(self.panes.main_mut().transcript_mut(), |id| {
            still_running.contains(id)
        });
    }

    /// Quit the session. If a turn is running, cancel it first — which
    /// autosaves the in-progress transcript — so quitting mid-turn (Ctrl+Q,
    /// double Ctrl+C, `/exit`) never drops the visible
    /// user message or a partial reply.
    fn request_quit(&mut self) {
        self.request_quit_with(true);
    }

    /// Quit requested by the remote hub: cancel an active turn without putting
    /// queued prompts back into the local composer.
    fn request_quit_from_hub(&mut self) {
        self.request_quit_with(false);
    }

    fn request_quit_with(&mut self, restore_queued: bool) {
        if restore_queued {
            if self.running() || self.turn_handle.is_some() {
                // The cancel discards every peer message the mailbox holds; on the
                // way out each is a message the exit report owes its sender. Count
                // the exact envelopes `cancel_turn` drains, so `shutdown_messaging`
                // does not count them again and nothing accepted right before the
                // drain goes uncounted.
                self.messaging.undelivered_on_exit += self.cancel_turn();
            }
        } else if self.running() || self.turn_handle.is_some() {
            let outcome = self.cancel_model_turn(false);
            self.messaging.undelivered_on_exit += outcome.peer_count;
        } else {
            let pending = self.registry.drain_pending(hrdr_agent::MAIN_KEY);
            self.messaging.undelivered_on_exit += pending
                .iter()
                .filter(|envelope| envelope.from.is_peer())
                .count();
        }
        self.should_quit = true;
    }

    /// Await a turn task aborted on the quit path so its future is dropped and
    /// the agent lock released, making the subsequent final autosave's
    /// `try_lock` reliably succeed. A no-op when nothing was cancelled; awaiting
    /// an already-terminated handle returns immediately.
    pub(crate) async fn reap_cancelled_turn(&mut self) {
        if let Some(handle) = self.quit_reap.take() {
            let _ = handle.await;
        }
    }

    /// True exactly once after a turn caught a tool panic: the terminal driver
    /// must re-enter the alt screen before its next frame. Clears the flag.
    pub(crate) fn take_terminal_lost(&self) -> bool {
        self.terminal_lost.swap(false, Ordering::AcqRel)
    }

    /// True exactly once after the glyph set or colour depth changed: the
    /// terminal driver clears the screen before its next frame, so the previous
    /// frame's substitutions cannot survive ratatui's diff. Clears the flag.
    pub(crate) fn take_repaint(&mut self) -> bool {
        std::mem::take(&mut self.repaint)
    }

    fn send_main(&mut self, input: &str) {
        let _ = self.send_main_ex(input, true);
    }

    /// Send `input` to the session's agent through its input queue, which says
    /// what happens next ([`hrdr_agent::InputQueue::submit`]): an idle agent
    /// gets a turn now, and a busy one reads the message before its next
    /// request. When the turn or compaction ends without one, the `Done`,
    /// `Compacted` and `CacheExpiryCompacted` handlers relaunch for it
    /// ([`Self::run_due_input`]).
    fn send_main_ex(&mut self, input: &str, take_pending_attachments: bool) -> Result<(), String> {
        self.cancel_pending_auto_resume();
        // Prepare the outgoing message: expand `@file` mentions and route any
        // `@agent` mention to the matching sub-agent via a delegation directive.
        let steer = self.prepare_main_steer(input, take_pending_attachments);
        // Queue the message first. The mailbox is bounded, and a refusal must
        // leave nothing behind: reserving the id first would mint a session, mark
        // a turn in progress and seed its mirror with a message the agent never
        // gets.
        let sent = steer.sent.clone();
        let admitted = self.queue_main_ex(steer, take_pending_attachments);
        let start = admitted == Ok(hrdr_agent::Admitted::StartTurn);
        if start {
            // Reserve the session id from what the user actually sent (seeds the
            // saved mirror so a first save is named), then launch the turn over
            // the opener now queued on the agent's own mailbox. `run` drains it,
            // emits `Steered`, and the frontend folds that into the user entry;
            // nothing is pushed into the transcript here. `launch_turn` is the
            // reservation's only consumer and it runs after both of the steps
            // above.
            self.reserve_session_id_with_turn(&sent, true);
        }
        self.run_deferred_startup_work();
        if start {
            self.launch_turn();
        }
        admitted.map(|_| ())
    }

    /// Tell the session's agent the user set its goal: one harness note,
    /// "The user set the goal: <text>", sent the way any input is sent
    /// ([`hrdr_agent::InputQueue::submit_note`]) — an idle agent opens a turn
    /// with it, a busy one takes it at its next round boundary. The note
    /// informs; the model decides what to do with it. A refusal is returned
    /// for the caller to report; the goal stays set either way.
    pub(crate) fn send_goal_note(&mut self, text: &str) -> Result<(), String> {
        self.cancel_pending_auto_resume();
        let admitted = self
            .registry
            .input_queue(hrdr_agent::MAIN_KEY)
            .submit_note(hrdr_app::goal_set_note(text))
            .map_err(input_refusal)?;
        let start = admitted == hrdr_agent::Admitted::StartTurn;
        if start {
            // As `send_main_ex`: reserve the id before launching — seeded from
            // what the user typed, so a session `/goal` opens is named for the
            // goal.
            self.reserve_session_id_with_turn(text, true);
        }
        self.run_deferred_startup_work();
        if start {
            self.launch_turn();
        }
        Ok(())
    }

    /// Queue a message for the session's agent, or put it back where it was
    /// typed and say so.
    ///
    /// The mailbox is bounded, so a burst past its limits is a refusal a pane has
    /// to show: a message dropped in silence reads back as one that was sent. The
    /// attachments ride back with the text when it is refused — an
    /// [`hrdr_tools::Attachment`]'s bytes live behind an `Arc`, so holding a copy
    /// costs a pointer — and are only noted in the transcript once the agent has
    /// taken the message.
    ///
    /// Remote hub commands pass `restore_on_refusal = false`: a failure must not
    /// overwrite the local composer or its pending attachments.
    fn queue_main_ex(
        &mut self,
        steer: hrdr_agent::Steer,
        restore_on_refusal: bool,
    ) -> Result<hrdr_agent::Admitted, String> {
        let display = steer.display.clone();
        let attachments = steer.attachments.clone();
        let refused = match self
            .registry
            .input_queue(hrdr_agent::MAIN_KEY)
            .submit(steer)
        {
            Ok(admitted) => {
                self.note_attachments(&attachments);
                return Ok(admitted);
            }
            Err(refused) => refused,
        };
        let not_queued = |why: &str| {
            if restore_on_refusal {
                format!("{why} — that message was not queued and is back in the input box")
            } else {
                format!("{why} — that message was not queued")
            }
        };
        let msg = match refused {
            // Refused on an empty queue too, so calling it a full queue would
            // promise a retry that cannot work.
            hrdr_agent::InputRefused::TooLarge { .. } => format!(
                "{} — shorten it or split it into several messages",
                input_refusal(refused)
            ),
            hrdr_agent::InputRefused::Unavailable | hrdr_agent::InputRefused::QueueFull => {
                not_queued(&input_refusal(refused))
            }
        };
        if restore_on_refusal {
            self.restore_composer(&display, attachments);
            self.system(msg.clone());
        }
        Err(msg)
    }

    /// Run a turn against the model. Any opener is drained from the agent's steering
    /// queue by `run` itself (queued by [`Self::send_main_ex`]); an opener-less call
    /// exists to hand the agent something already in its history (a `!command`'s
    /// output, a landed background result). The user message is shown by folding the
    /// `Steered` event `run` emits — not by pushing an entry here — so a normal
    /// message and a steering message reach the transcript the same way.
    fn launch_turn(&mut self) {
        // An Esc armed against the *previous* turn must not carry over and kill
        // this one on a single press.
        self.cancel_armed = false;
        // Keep last_usage so the status-bar context size persists between turns;
        // it's refreshed when this turn's Usage event arrives.
        let tx = self.tx.clone();
        // The coalescing sink is shared by the two hooks below: one feeds it, the
        // other flushes what it still holds once the turn is over.
        let sink = Arc::new(std::sync::Mutex::new(EventSender::new(tx.clone())));
        let terminal_lost = self.terminal_lost.clone();
        let on_event = {
            let sink = Arc::clone(&sink);
            move |ev| {
                sink.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .send(ev)
            }
        };
        // The turn belongs to the registry: it starts the clock, runs the agent,
        // guards against a panicking tool, records every event on the agent's own
        // entry, and marks it idle again on every exit — including cancellation.
        // This frontend only says how to surface it.
        self.turn_handle =
            self.registry
                .start_turn(hrdr_agent::MAIN_KEY, on_event, move |outcome| async move {
                    if outcome.panicked {
                        // The panic hook already left the alt screen and dropped raw
                        // mode; tell the driver to restore before it draws again.
                        terminal_lost.store(true, Ordering::Release);
                    }
                    // Flush anything the coalescing sink still holds (a stall that
                    // outlived the turn) before signalling completion, so no tool/state
                    // event is lost and `Done` never overtakes them.
                    let queued = sink
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take_backlog();
                    for msg in queued {
                        if tx.send(msg).await.is_err() {
                            return;
                        }
                    }
                    let _ = tx.send(TurnMsg::Done(outcome.error)).await;
                });
        self.turn_handle_is_compaction = false;
        if self.turn_handle.is_none() {
            // The session's agent is registered before any input can reach here, so
            // this is unreachable in practice — but a silently dropped turn would
            // look like a hang, so say so. The launch failed, so only sync the
            // registration (never emit `TurnStart` for a turn that never started).
            self.clear_turn_in_progress();
            self.system("no agent to run this turn on".to_string());
            self.sync_hub_registration();
        } else {
            self.file_watch.begin_turn();
            self.mark_turn_in_progress();
            self.notify_hub_turn_start();
        }
    }

    /// Launch a turn whose opener enters the model's history but is NOT shown in
    /// the transcript (`/init`). The prompt is pushed as a user note, then an
    /// opener-less turn runs against it — so the model acts on the instruction
    /// without it appearing as something the user typed. The queue-driven opener
    /// path is deliberately not used: it emits `Steered`, which the frontend would
    /// fold into a visible user entry.
    fn launch_hidden(&mut self, prompt: String) {
        self.push_hidden_note(prompt);
        self.launch_turn();
    }

    fn push_hidden_note(&mut self, prompt: String) {
        // The command guard ensured no turn is running, so the lock is free; push
        // the note synchronously so it precedes the request the opener-less turn
        // issues. On the off chance the lock is momentarily held, fall back to a
        // task — it still lands before `run`'s first request, which waits on the
        // same lock.
        match self.agent.try_lock() {
            Ok(mut a) => a.push_user_note(prompt),
            Err(_) => {
                let agent = self.agent.clone();
                tokio::spawn(async move {
                    agent.lock().await.push_user_note(prompt);
                });
            }
        }
    }

    /// Connect the configured MCP servers on a background task, posting their
    /// status notices back to the UI loop via [`TurnMsg::McpConnected`]. Keeps
    /// the connection off the startup path: spawned at launch without waiting
    /// for auto-resume. All of its notices are held while auto-resume is pending
    /// or an adoption switch runs, and shown once both have settled (see
    /// [`TurnMsg::McpConnected`]'s arm in [`Self::on_turn_msg`]). Skipped when
    /// no enabled `[[mcp]]` server is configured and no hook notice needs
    /// connecting for, since `connect_mcp` still carries the jailed-hooks notice
    /// to the session's agent.
    pub(crate) fn spawn_connect_mcp(&self) {
        let jailed_hooks = hrdr_agent::hooks_off_in_jail(
            hrdr_agent::effective_sandbox(self.cfg.sandbox, self.cfg.read_only),
            &self.cfg.hooks,
        );
        if self.cfg.mcp.iter().all(|c| c.disabled) && !jailed_hooks {
            return;
        }
        let agent = self.agent.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let notices = agent.lock().await.connect_mcp().await;
            if !notices.is_empty() {
                let _ = tx.send(TurnMsg::McpConnected(notices)).await;
            }
        });
    }

    /// Surface the status lines returned by [`hrdr_agent::Agent::connect_mcp`].
    fn apply_mcp_connect_notices(&mut self, notices: Vec<String>) {
        for notice in notices {
            self.push_entry(Entry::system(notice));
        }
    }

    /// Ring the terminal bell when a turn finishes (shared gate: enabled +
    /// ran at least [`hrdr_app::BELL_MIN_SECS`], so quick replies stay silent).
    fn maybe_bell(&self) {
        let elapsed = self
            .registry
            .turn(hrdr_agent::MAIN_KEY)
            .and_then(|t| t.started)
            .map(|t| t.elapsed().as_secs_f64());
        if hrdr_app::should_bell(self.bell, elapsed) {
            use std::io::Write;
            let mut out = std::io::stdout();
            let _ = out.write_all(b"\x07"); // BEL
            let _ = out.flush();
        }
    }

    /// Run a compaction pass on the background task, reporting via `TurnMsg`.
    fn spawn_compaction(&mut self, instructions: Option<String>) {
        let pane = self.panes.active();
        // Refused with a notice when the pane has no agent; nothing else to do.
        let _ = self.spawn_compaction_for(pane, instructions);
    }

    /// The queued-`/compact` entry point: queue the request (and the pane it
    /// was made on) on the session's input queue, in order with the messages
    /// around it, and announce it. [`Self::run_due_input`] runs it once what
    /// was queued before it has had its turn; messages sent after it wait for
    /// it. Deliberately NOT a steer — a steer reaches the model mid-turn; a
    /// compaction must wait for the turn to finish so the summary sees the
    /// whole conversation.
    ///
    /// Refused on a pane with no agent behind it (a run restored from a saved
    /// session, or one released while being read): there is no conversation to
    /// summarize, and queueing it would run the pass on the wrong agent later.
    fn queue_compaction(&mut self, instructions: Option<String>) {
        let pane = self.panes.active();
        if self.agent_for(pane).is_none() {
            let notice = self.no_agent_notice_for(pane);
            self.system(notice);
            return;
        }
        let command = hrdr_agent::QueuedCommand::Compact {
            agent: pane.key(),
            instructions,
        };
        let current = if self.turn_handle_is_compaction {
            "compaction"
        } else {
            "turn"
        };
        let notice = match self
            .registry
            .input_queue(hrdr_agent::MAIN_KEY)
            .queue_command(command)
        {
            Ok(()) => format!("compact queued — runs after the current {current} ends"),
            Err(_) => "there is no agent to send to — that /compact was not queued".to_string(),
        };
        self.system(notice);
    }

    /// How many commands wait on the session's input queue.
    pub(crate) fn queued_commands(&self) -> usize {
        self.registry
            .input_queue(hrdr_agent::MAIN_KEY)
            .queued_commands()
    }

    /// Run whatever the session's input queue says is due now that a turn or a
    /// compaction has ended ([`hrdr_agent::InputQueue::take_due`]): a turn for
    /// the messages still queued — `run` drains the head as its opener and emits
    /// `Steered`, which the frontend folds into the user entry — or a queued
    /// `/compact`, alone, once the messages queued before it have had theirs.
    /// Nothing while the agent, or this frontend's own task slot, is busy.
    ///
    /// A queued `/compact` refused when it comes due (its pane's agent was
    /// released since) starts nothing and sends no `TurnMsg`, so nothing would
    /// ask again: the queue is asked again at once, and the messages it
    /// released get their turn.
    fn run_due_input(&mut self) {
        if self.turn_handle.is_some() {
            return;
        }
        while let Some(due) = self.registry.input_queue(hrdr_agent::MAIN_KEY).take_due() {
            let started = match due {
                hrdr_agent::Due::Turn => {
                    self.launch_turn();
                    true
                }
                hrdr_agent::Due::Command(hrdr_agent::QueuedCommand::Compact {
                    agent,
                    instructions,
                }) => self.spawn_compaction_for(hrdr_app::PaneId(agent), instructions),
            };
            if started {
                return;
            }
        }
    }

    /// Run a compaction pass on the background task for a specific pane,
    /// reporting via `TurnMsg`. Whether it started: a refused pass sends no
    /// `TurnMsg`, so nothing will settle after it.
    ///
    /// Refused when the pane has no agent behind it: a run restored from a saved
    /// session is view-only history. The registry is checked *before*
    /// `begin_turn`, so a refused pass records no turn (and no events) against a
    /// row it never ran.
    #[must_use]
    fn spawn_compaction_for(&mut self, id: hrdr_app::PaneId, instructions: Option<String>) -> bool {
        // Compaction acts on the conversation you are looking at. `run_compaction`
        // takes any agent — a sub-agent's history fills a context window like any
        // other, and it is the agent's own to manage.
        // Summarizing is the model working: its own clock, no tools — on the agent
        // doing the work, so the pane that shows busy is the one being summarized.
        // Keyed to main regardless, this said a sub-agent's `/compact` was the main
        // conversation working.
        let Some(agent) = self.agent_for(id) else {
            let notice = self.no_agent_notice_for(id);
            self.system(notice);
            return false;
        };
        self.registry.begin_turn(id.key());
        let tx = self.tx.clone();
        // Compaction's model calls are recorded on the agent's own registry
        // entry, exactly as a turn's are (see `AgentRegistry::start_turn`) —
        // that entry is what every pane is rebuilt from each frame, so the
        // counters pick them up without this task touching pane state. Before
        // this they were recorded nowhere: their cost reached the session total
        // and their tokens reached nothing.
        let live = self.registry.clone();
        let handle = tokio::spawn(async move {
            let res = hrdr_app::run_compaction(agent, instructions, &mut |ev| {
                live.record(id.key(), &ev);
            })
            .await;
            let _ = tx.send(TurnMsg::Compacted(id, res)).await;
        });
        self.turn_handle = Some(handle);
        self.turn_handle_is_compaction = true;
        self.sync_hub_registration();
        true
    }

    /// On an idle tick, compact while the session's prompt cache is still warm.
    /// Cheap when not due: the agent decides under a `try_lock`, and only a
    /// `true` answer spawns a summarization.
    pub(crate) fn maybe_compact_expiring_cache(&mut self) {
        // Idle only: no turn, no compaction in flight, and no `/compact` queued
        // behind one — a manual compaction is the user's call on the same
        // conversation, so the idle trigger must not get there first.
        if self.running()
            || self.compacting()
            || self.turn_handle.is_some()
            || self.queued_commands() > 0
        {
            return;
        }
        let due = self
            .agent
            .try_lock()
            .map(|agent| agent.cache_expiry_compaction_due())
            .unwrap_or(false);
        if due {
            self.spawn_cache_expiry_compaction();
        }
    }

    /// Run [`Agent::maybe_compact_expiring_cache`] on the session's agent in the
    /// background, so the idle UI keeps drawing while it summarizes.
    fn spawn_cache_expiry_compaction(&mut self) {
        self.registry.begin_turn(hrdr_agent::MAIN_KEY);
        let agent = self.agent.clone();
        let tx = self.tx.clone();
        let live = self.registry.clone();
        let handle = tokio::spawn(async move {
            let mut agent = agent.lock().await;
            let mut on_event = |ev| live.record(hrdr_agent::MAIN_KEY, &ev);
            let report = agent.maybe_compact_expiring_cache(&mut on_event).await;
            drop(agent);
            let _ = tx.send(TurnMsg::CacheExpiryCompacted(report)).await;
        });
        self.turn_handle = Some(handle);
        self.turn_handle_is_compaction = true;
        self.sync_hub_registration();
    }

    /// Record a submitted input for Up/Down recall (shared browser).
    fn record_history(&mut self, input: &str) {
        self.history.record(input);
    }

    /// Recall the previous (older) submission into the input.
    fn history_prev(&mut self) {
        self.suppress_completions = true;
        let current = self.editor.content();
        if let Some(text) = self.history.recall_prev(&current) {
            self.editor.replace_content(&text);
        }
    }

    /// Take the newest message still queued for the pane on screen back into the
    /// input box, so it can be edited before it is said. `false` when there was
    /// nothing queued and the caller should fall through to history.
    ///
    /// Up already means "the last thing I typed". While a turn runs, that is not
    /// the newest history entry — it is the message sitting in the queue, which is
    /// both more recent and the only one still changeable: history has already
    /// been delivered, and this has not. So an empty box gives the queue first.
    ///
    /// **Taking it off the queue is the point, not a side effect.** Leaving it
    /// there and merely copying the text would send it twice — once when the queue
    /// drains and again when the edit is submitted — which is exactly the bug the
    /// user would then have to notice. Cancelling a turn already hands queued
    /// messages back this way (`cancel_turn`), so the input box is the established
    /// place for a message that has left the queue but not yet been said.
    ///
    /// Keyed to the ACTIVE pane, because the queue is the agent's: typing at a
    /// sub-agent's pane queues on that sub-agent, and Up there must take back what
    /// was said to it rather than something waiting for the main agent.
    fn take_queued_into_input(&mut self) -> bool {
        let key = self.panes.active_pane().id.key();
        let Some(envelope) = self.registry.take_newest_human_pending(key) else {
            return false;
        };
        let steer = envelope.body;
        // The recalled text is a draft again, so keep the completion popup dormant
        // over it — the same reason `history_prev` does.
        self.suppress_completions = true;
        // `display`, not `sent`: what the user typed, before `@file` mentions were
        // expanded into it. They get to edit their sentence, not a file dump — and
        // submitting expands it again.
        self.editor.replace_content(&steer.display);
        // Drop the pending block right away rather than at the next frame's sync,
        // so the message is never on screen in two places at once.
        self.sync_panes();
        true
    }

    /// Move toward newer submissions; past the newest, restore the draft.
    fn history_next(&mut self) {
        self.suppress_completions = true;
        let current = self.editor.content();
        if let Some(text) = self.history.recall_next(&current) {
            self.editor.replace_content(&text);
        }
    }

    pub(crate) fn on_turn_msg(&mut self, msg: TurnMsg) {
        match msg {
            TurnMsg::Event(ev) => {
                // Ignore buffered events after cancellation — and only then.
                // Neither signal answers this alone: the turn clears the agent's
                // `running` flag itself as it ends (`RunGuard`), so trailing messages
                // from a turn that finished *normally* would be dropped if that were
                // the test; and a turn driven without a handle (a queued message
                // waiting on the agent's own queue) still has events worth applying.
                // A cancelled turn is the one case where both are gone.
                if self.turn_handle.is_some() || self.running() {
                    self.apply_event(ev);
                }
            }
            TurnMsg::SwitchEvent(pane, ev) => {
                self.registry.record(pane.key(), &ev);
                self.sync_panes();
            }
            TurnMsg::SwitchComplete(pane, token, mut completion) => {
                if self.adoption_switch == Some(token) {
                    self.adoption_switch = None;
                    // The adoption wrote the saved session's identity into the
                    // chrome ahead of the switch; refused, the agent never left
                    // what it was on. Put that back before the held startup
                    // checks run: the context probe's answer names the agent's
                    // model, and is dropped while the chrome names another.
                    if let Some(identity) = completion.stayed_on.take() {
                        self.update_chrome(pane, |s| {
                            s.model = identity.model;
                            s.base_url = identity.base_url;
                            // `publish_chrome` lands the window on the entry too;
                            // this is the contract, not the only writer.
                            s.usage.context_window = identity.context_window;
                        });
                    }
                    self.run_deferred_startup_work();
                }
                if pane == hrdr_app::PaneId::MAIN {
                    if completion.usage_emitted || completion.history_changed {
                        self.autosave();
                    }
                    self.sync_hub_registration();
                }
                // A launch message held behind the startup model picker was waiting
                // for exactly this: the switch it picked has landed (the agent is
                // no longer locked, so the turn queues behind nothing), or the pick
                // was refused — and then the words go back to the input box, never
                // out on the identity that was refused.
                if pane == hrdr_app::PaneId::MAIN && self.held_startup_input.is_some() {
                    if completion.succeeded {
                        if let Some(input) = self.held_startup_input.take() {
                            self.submit_input(input);
                        }
                    } else {
                        self.restore_held_startup_input();
                    }
                }
            }
            TurnMsg::System(text) => {
                // An async/passive line (e.g. a late `/models` result) is
                // transient session chrome: a toast, never a transcript entry.
                self.toasts.info(text);
                // Do NOT reset scroll_offset here: this is an async/passive line
                // (e.g. a late `/models` result). Resetting would yank the user's
                // view when they are scrolled up reading back-scroll. When the
                // user is already following (offset == 0), it stays 0 unchanged.
            }
            TurnMsg::Popup(text) => {
                self.popup = Some(NoticePopup::new(text));
            }
            TurnMsg::ProviderUsageRefreshed(snapshots) => {
                self.provider_usage = snapshots;
                self.apply_refusal_quotas();
                self.publish_provider_usage();
                self.provider_usage_loading = false;
                if self
                    .popup
                    .as_ref()
                    .is_some_and(|p| p.kind == PopupKind::Usage)
                {
                    let text = self.render_usage_page();
                    if let Some(popup) = &mut self.popup {
                        popup.text = text;
                    }
                }
            }
            TurnMsg::Diff(text) => {
                self.push_entry(Entry::diff(text));
                // Same rationale as TurnMsg::System above: passive async output.
            }
            TurnMsg::Ask => {
                self.install_next_ask();
            }
            TurnMsg::HubCommand(cmd) => {
                self.handle_hub_command(cmd);
            }
            TurnMsg::HubDisconnect(generation) => {
                if self.hub_generation == generation
                    && matches!(
                        self.pending_hub_disconnect,
                        Some(HubDisconnectState::Flushing(flushing)) if flushing == generation
                    )
                {
                    self.pending_hub_disconnect = None;
                    self.disconnect_hub();
                }
            }
            TurnMsg::Done(err) => {
                // A cancelled turn took the handle with it *and* marked the agent
                // idle; a `Done` arriving after that is stale. Both signals are
                // needed — see the `Event` arm above.
                if self.turn_handle.take().is_none() && !self.running() {
                    return;
                }
                self.turn_handle_is_compaction = false;
                self.drain_asks_cancelled();
                self.registry.end_turn(hrdr_agent::MAIN_KEY);
                self.turn_unseen = true;
                // `refresh_subagent_dir` may have skipped this while the completed
                // turn held the mutex. Retry now, before saving or launching queued
                // steering, so every following request carries the durable id.
                self.reassert_session_id();
                // The agent lock is free again: the sub-agent list (and cwd) that
                // `agent_names`/`agent_cwd` read under `try_lock` is now the real
                // one, so the completion popup cached while the turn held the lock
                // (empty sub-agent names) must be recomputed, not served stale.
                self.bump_completion_generation();
                // The turn is over — clear any sub-agents still in the live panel
                // (an interrupted turn may not have delivered their ToolEnd).
                if let Some(e) = &err {
                    self.push_entry(Entry::system(format!("[error] {e}")));
                }
                // Flush any remaining debounced watched-file changes before
                // closing the turn and appending its stats footer.
                self.end_watched_turn();
                // Append the final stats for the turn (before stats are reset by
                // any queued turn that spawns next).
                if let Some(stats) = self.turn_stats() {
                    self.push_entry(Entry::stats(stats));
                }
                // Age out completed TODOs once per turn.
                // NOTE: TODO ageing is the agent's now (`Agent::age_todos`, at turn
                // end). The list is agent state the model re-reads every turn, so
                // doing it only here meant a headless run — and every delegated
                // sub-agent — kept its finished items forever and paid for them in
                // context on every request.
                // Notify on completion of a non-trivial turn (if enabled).
                self.maybe_bell();
                // Persist the completed turn into the active session, if any.
                //
                // This save is what syncs `state.messages` (and `state.cwd`)
                // from the agent: a plain-text answer emits no `History` event —
                // that lands at the end of a tool round — so `persist_mid_turn`
                // never saw it.
                self.autosave();
                // The autosave above may have minted the real session id/name;
                // notify after it so the hub sees the final identity and idle state.
                self.notify_hub_turn_end(err);
                // NOTE: an `/init` turn does NOT re-seed the system prompt with the
                // `AGENTS.md` it just wrote. The agent wrote it — it has the content
                // in its context already, and injecting it again would say the same
                // thing twice. The next conversation (`/new`) starts from the file on
                // disk, which is where a change belongs — and so does the next
                // compaction, which rebuilds like a fresh session.
                // NOTE: no auto-compaction here any more. The agent compacts itself
                // when its context fills (`Agent::maybe_self_compact`), before each
                // request rather than only between turns — so it also protects a
                // long tool-calling turn, and it works identically with no UI
                // attached (headless, and every delegated sub-agent). A frontend
                // copy of the same threshold only re-compacted what the agent had
                // just compacted. `/compact` remains, as a deliberate user action.
                // The turn ended without draining what was queued (the model
                // answered instead of calling a tool), or with a `/compact` queued:
                // run what is due. Messages queued before the `/compact` get their
                // turn first (a compaction must see the whole conversation); the
                // ones after it wait for it.
                self.run_due_input();
            }
            TurnMsg::MessagingStarted(published, provisional, result) => {
                self.on_messaging_started(published, provisional, result);
            }
            TurnMsg::MessagingRefreshed(runtime, published, provisional, result) => {
                self.on_messaging_refreshed(runtime, published, provisional, result);
            }
            TurnMsg::PeerReady | TurnMsg::MainMessageReady | TurnMsg::MessagingRetry => {}
            TurnMsg::FileIndex(cwd, files) => {
                self.file_index = files;
                self.bump_completion_generation();
                self.file_index_building = false;
                if self.file_index_dirty {
                    // A filesystem change landed while the walk was running —
                    // this freshly built list is already stale. Keep the cache
                    // invalidated; the next `@` keystroke builds again.
                    self.file_index_dirty = false;
                    self.file_index_cwd = None;
                } else {
                    self.file_index_cwd = Some(cwd);
                }
            }
            TurnMsg::FileIndexDirty => self.on_file_index_dirty(),
            TurnMsg::FileWatchEvents(paths) => {
                self.on_file_index_dirty();
                self.file_watch.record_paths(paths, Instant::now());
            }
            TurnMsg::FileWatcherReady {
                generation,
                watcher,
            } => {
                if generation == self.file_watcher_generation {
                    self.file_watcher = Some(*watcher);
                }
            }
            TurnMsg::McpConnected(notices) => {
                if self.auto_resume_pending() || self.adoption_switch.is_some() {
                    self.deferred_mcp_notices.extend(notices);
                } else {
                    self.apply_mcp_connect_notices(notices);
                }
            }
            TurnMsg::ExtensionsDiscovered {
                generation,
                commands,
                skills,
            } => {
                if generation == self.extensions_generation {
                    self.commands = commands;
                    self.skills = skills;
                    self.completion_cache = None;
                    self.bump_completion_generation();
                }
            }
            TurnMsg::AutoResumeLoaded { generation, loaded } => {
                if generation != self.auto_resume_generation {
                    drop(loaded);
                    return;
                }
                self.auto_resume_in_flight = false;
                if self.running() || self.state().id.is_some() || !self.state().messages.is_empty()
                {
                    drop(loaded);
                    self.run_deferred_startup_work();
                    return;
                }
                if let Some(loaded) = loaded {
                    let (id, session, lock, backfill) = *loaded;
                    self.active_lock = Some(lock);
                    self.auto_resume_state(session.state, id.clone());
                    if let Some(spec) = backfill
                        && spec.end_offset > 0
                    {
                        self.spawn_transcript_backfill(id, spec);
                    }
                }
                self.run_deferred_startup_work();
            }
            TurnMsg::TranscriptBackfill {
                generation,
                session_id,
                mut older_entries,
            } => {
                if generation != self.transcript_backfill_generation
                    || self.state().id.as_deref() != Some(session_id.as_str())
                    || older_entries.is_empty()
                {
                    return;
                }
                hrdr_agent::settle_restored_entries(&mut older_entries);
                for entry in &mut older_entries {
                    entry.refresh_hash();
                }
                let prepended_len = older_entries.len();
                self.panes.main_mut().prepend_transcript(older_entries);
                // `scroll_offset` is measured from the bottom, so prepending older
                // history above the viewport keeps the exact same visible lines
                // in view with zero jump. Only entry-index click/jump targets on
                // the main pane shift by `prepended_len`.
                if self.panes.active().is_main() {
                    self.tool_hits.clear();
                    self.row_hits.clear();
                    self.pending_scroll_entry = self
                        .pending_scroll_entry
                        .map(|idx| idx.saturating_add(prepended_len));
                    self.skip_scroll_growth_pin = true;
                }
                self.invalidate_transcript_view();
            }
            TurnMsg::SaveDone { seq, result } => {
                self.on_save_done(seq, result);
            }
            TurnMsg::Identity(id, reference, base_url, window, report) => {
                // The agent has taken it; the chrome may now say so.
                self.update_chrome(id, |s| s.model = reference);
                if let Some(url) = base_url {
                    self.update_chrome(id, |s| s.base_url = url);
                }
                self.set_pane_context_window(id, window);
                // The endpoint changed, so its quota did too: clearing both
                // reports beside the window is what keeps a pane from going on
                // reporting the account it just left (Anthropic's rate limits,
                // a ChatGPT plan's windows) — and from keeping a fresh report
                // the switch's compaction may have stamped on the way through.
                self.update_chrome(id, |s| {
                    s.usage.rate_limits = None;
                    s.usage.quota = None;
                });
                if let Some(report) = report {
                    self.update_chrome(id, |s| s.usage.set_last(Some((report.context_after, 0))));
                }
                if id == hrdr_app::PaneId::MAIN {
                    self.sync_hub_registration();
                }
            }
            TurnMsg::ContextWindow(id, model, tokens) => {
                // The endpoint was probed; honor its advertised max (drives
                // "X of Y" + the auto-compaction trigger) for the agent that was
                // probed — but only while it is still on the model that was asked
                // about. A startup auto-resume can swap a saved session (and its
                // model and window) in while the probe for the launch model is in
                // flight, and the late answer must not shrink the resumed window.
                //
                // A pane with no agent behind it — a run restored from a saved
                // session — has nothing to hand it to, and its chrome is the saved
                // record's: the probe's answer would describe a conversation that
                // no longer exists.
                let Some(agent) = self.agent_for(id) else {
                    return;
                };
                self.update_chrome(id, |s| {
                    if s.model == model {
                        s.usage.context_window = Some(tokens);
                    }
                });
                // Hand it to that agent as well. The probe is the only place this
                // figure exists, and keeping it in frontend state is what left the
                // agent unable to tell how full it was — so it could never compact
                // itself, and nor could any sub-agent that inherited from it.
                tokio::spawn(async move {
                    let mut a = agent.lock().await;
                    if *a.model_ref() == model {
                        a.set_context_window(Some(tokens));
                    }
                });
            }
            TurnMsg::BrowserLogin(outcome) => self.on_browser_login(outcome),
            TurnMsg::ModelCatalog {
                generation,
                models,
                source,
                warning,
            } => self.apply_catalog_result(generation, models, source, warning),
            TurnMsg::AcpModelCatalog {
                generation,
                discovered,
            } => self.apply_acp_catalog_result(generation, discovered),
            TurnMsg::ProviderModelsRefreshed => self.rebuild_model_selector_choices(),
            TurnMsg::ConfigChanged => self.maybe_reload_config(),
            TurnMsg::StatusLine(generation, result) => {
                // A failure the reader has not been told about becomes a notice:
                // a command that quietly paints nothing would otherwise look
                // like one that is simply not configured.
                if let Some(reason) = self.status_line.on_result(generation, result) {
                    self.system(reason);
                }
            }
            TurnMsg::Compacted(pane, res) => {
                self.turn_handle = None;
                self.turn_handle_is_compaction = false;
                self.registry.end_turn(pane.key());
                // The gauge's reading described the pre-compaction history.
                // When the pass actually shrank it, swap in the report's
                // post-compaction estimate so the bar shows how much room the
                // summary bought — clearing it to zero claimed the context was
                // empty. A no-op compaction leaves the reading alone: nothing
                // changed, so it is still accurate. Through `update_chrome`,
                // so it lands on the compacted agent's registry entry — which
                // is what every pane, main included, is rebuilt from each
                // frame; a write to the pane alone was undone at the next draw.
                if let Ok(report) = &res
                    && report.shrank()
                {
                    self.update_chrome(pane, |s| s.usage.set_last(Some((report.context_after, 0))));
                }
                self.push_entry(Entry::system(hrdr_app::compaction_message(&res)));
                if res.is_ok() {
                    self.autosave();
                }
                self.scroll_offset = 0;
                // Resume any queued work now that the context is compact: the
                // messages that waited for it, or another `/compact` typed while
                // this one ran.
                self.run_due_input();
                self.sync_hub_registration();
            }
            TurnMsg::CacheExpiryCompacted(report) => {
                self.turn_handle = None;
                self.turn_handle_is_compaction = false;
                self.registry.end_turn(hrdr_agent::MAIN_KEY);
                if let Some(report) = report {
                    if report.shrank() {
                        self.update_chrome(hrdr_app::PaneId::MAIN, |s| {
                            s.usage.set_last(Some((report.context_after, 0)))
                        });
                    }
                    // The agent already emitted its Notice; the transcript
                    // renders it, and the summary is what must survive a resume.
                    self.autosave();
                }
                // A message or a `/compact` sent while the idle pass ran was
                // queued behind it (the pass marks the agent running); it runs
                // now, as after any other compaction.
                self.run_due_input();
                self.sync_hub_registration();
            }
        }
    }

    /// Format the final stats line for the just-finished turn, if it produced
    /// any output.
    fn turn_stats(&self) -> Option<String> {
        let turn = self.registry.turn(hrdr_agent::MAIN_KEY)?;
        turn.started?;
        hrdr_app::turn_stats_line(hrdr_app::TurnStatsLine {
            // The model's working time, excluding the tool calls it waited on.
            elapsed_secs: turn.infer_elapsed().as_secs_f64(),
            // The slice of it that was actual generation — what the rate is over.
            gen_secs: turn.decode_elapsed().as_secs_f64(),
            ttft_secs: turn.ttft(),
            out_tokens: turn.out_tokens(),
            tok_per_sec: turn.tok_per_sec(),
            usage: self.state().usage.last(),
            cached_tokens: turn.last_cached_tokens,
            reasoning_tokens: turn.last_reasoning_tokens,
        })
    }

    /// A detached sub-agent or background command finished while nothing was running: wake
    /// the model so it reacts to the result instead of sitting on it until the
    /// user's next message.
    ///
    /// `Agent::run` folds finished background tasks into the conversation before
    /// each request, so an empty turn is enough to deliver them — it pushes no
    /// user message of its own. Only fires when idle: a running turn already
    /// drains them at its next request, and a compaction is about to. A
    /// CANCELLED entry (`task_cancel`) never wakes anyone — the turn it would
    /// spawn has nothing to deliver.
    pub(crate) fn maybe_deliver_background(&mut self) {
        // A flush in progress holds the queue for the turn it is about to start.
        // A call that finishes inside that window (a waited-out tool does land
        // exactly there) must not launch a turn of its own and take it.
        if self.flush_in_flight {
            return;
        }
        // The user's `!command` slot follows the run: a finished or cancelled
        // one is no longer in flight, and its entry stays in the registry for
        // `/background` alone.
        if !self.user_command_running() {
            self.user_shell = None;
        }
        if self.running() || self.compacting() {
            return;
        }
        let ready = self
            .background_tasks
            .lock()
            .map(|v| v.iter().any(hrdr_tools::report_is_owed))
            .unwrap_or(false);
        if ready {
            self.launch_turn();
        }
    }

    /// Show the only on-screen hint a captured diagnostic gets: one warning
    /// toast per batch of unseen records, at most once per
    /// [`ERROR_TOAST_COOLDOWN`]. The TUI never prints a `tracing` record itself;
    /// `/errors` is where the detail lives. Returns `true` when a toast was
    /// pushed so the driver knows to redraw.
    pub(crate) fn poll_error_log(&mut self) -> bool {
        self.poll_error_log_from(hrdr_app::error_log::global())
    }

    fn poll_error_log_from(&mut self, log: &hrdr_app::error_log::ErrorLog) -> bool {
        if log.latest_id() <= self.errors_seen {
            return false;
        }
        // Records stay unacknowledged while cooling down, so the toast that does
        // fire counts the whole batch rather than only the newest record.
        let now = Instant::now();
        if self
            .errors_toast_at
            .is_some_and(|at| now.duration_since(at) < ERROR_TOAST_COOLDOWN)
        {
            return false;
        }
        let fresh = log.newer_than(self.errors_seen);
        let Some(last) = fresh.last() else {
            return false;
        };
        self.errors_seen = last.id;
        self.errors_toast_at = Some(now);
        self.toasts.warn(hrdr_app::error_log::unseen_notice(&fresh));
        true
    }

    /// Stand in for a flush being between its abort and its relaunch.
    #[cfg(test)]
    pub(crate) fn set_flush_in_flight_for_test(&mut self, in_flight: bool) {
        self.flush_in_flight = in_flight;
    }

    /// Messages handed to the running turn but not yet delivered.
    #[cfg(test)]
    pub(crate) fn steering_len_for_test(&self) -> usize {
        self.mailbox.len()
    }

    /// Start the inference clock from a test, without spawning a real turn.
    #[cfg(test)]
    pub(crate) fn resume_inference_for_test(&mut self) {
        self.registry.begin_turn(hrdr_agent::MAIN_KEY);
    }

    /// Apply a `/model` pick without driving the picker's UI — the same
    /// `apply_choice` call its confirm makes.
    #[cfg(test)]
    pub(crate) fn apply_model_choice_for_test(
        &mut self,
        provider: &str,
        model: &str,
        window: Option<u32>,
    ) {
        let mut host = commands::TuiHost {
            app: self,
            from_hub: false,
            hub_error: None,
        };
        hrdr_app::apply_choice(&mut host, provider, model.to_string(), window)
            .expect("the model switch is applied");
    }

    /// Handle one of the **main agent's** events.
    ///
    /// The transcript is not built here. It is built by replaying the agent's own
    /// record ([`hrdr_app::PaneSet::sync`]) — the same way a sub-agent's is, by the
    /// same reducer, from the same kind of record. There is one implementation of
    /// "what does this event do to a conversation", and it does not live in a
    /// frontend.
    ///
    /// What is left here is what is genuinely the terminal's: writing the session
    /// file, and the wall-clock it holds for a reasoning block's duration.
    fn apply_event(&mut self, ev: AgentEvent) {
        self.forward_agent_event_to_hub(&ev);
        // The agent already emits a steered message in the form the user typed it:
        // the queue carries both, so nothing here has to pair them up.
        // Mid-turn durability: the agent committed a round and sent its history.
        if let AgentEvent::History(messages) = &ev {
            self.persist_mid_turn(messages);
        }
        // The event is already recorded on the agent's own entry — its transcript,
        // its counters and its turn clock — by the turn that produced it
        // (`AgentRegistry::start_turn`), for every agent alike. Nothing is folded
        // here; this wake-up only brings the panes up to date with that record.
        self.sync_panes();
        if matches!(ev, AgentEvent::Quota(_)) {
            self.on_refusal_quota();
        }
        // The event reaches here on its own, without the stamp its record
        // holds, so it is stamped now. The turn sends each event as it
        // happens, so now trails it only by the channel: a `ToolStart` is
        // queued before its call writes anything and still reaches the watcher
        // before the events of its own writes. The skew can only make the call
        // look a little younger beside a sub-agent's.
        let changes = track_watched_tool_event(
            &mut self.file_watch,
            hrdr_app::PaneId::MAIN,
            &ev,
            Instant::now(),
        );
        self.emit_watched_file_changes(changes);
    }

    /// Next instant when a debounced watched-file change is due to flush.
    pub(crate) fn file_watch_deadline(&self) -> Option<Instant> {
        self.file_watch.next_flush_deadline()
    }

    /// Flush any debounced watched-file changes whose quiet window has elapsed
    /// by `now`. Returns `true` if at least one transcript entry was appended.
    pub(crate) fn flush_due_file_watch(&mut self, now: Instant) -> bool {
        // A sub-agent's calls reach the watcher only when the panes sync, which
        // may not have happened since it started writing: catch up first, or
        // its edit is flushed as nobody's and lands in the main pane.
        if self
            .file_watch
            .next_flush_deadline()
            .is_some_and(|due| due <= now)
        {
            self.sync_panes();
        }
        let changes = self.file_watch.flush_due(now);
        let emitted = !changes.is_empty();
        self.emit_watched_file_changes(changes);
        emitted
    }

    /// Show each change in its agent's pane. A change whose sub-agent has been
    /// released since is dropped: no pane is left that it belongs to.
    fn emit_watched_file_changes(&mut self, changes: Vec<hrdr_app::WatchedFileChange>) {
        for change in changes {
            let entries =
                std::iter::once(Entry::system(change.notice)).chain(change.diff.map(Entry::diff));
            if change.pane.is_main() {
                entries.for_each(|e| self.push_entry(e));
            } else if let Some(pane) = self.panes.pane_mut(change.pane) {
                entries.for_each(|e| pane.append_transcript(e));
            }
        }
    }
}

/// Why the session agent's input queue refused something, in the words a pane
/// shows the user.
fn input_refusal(refused: hrdr_agent::InputRefused) -> String {
    match refused {
        hrdr_agent::InputRefused::TooLarge { bytes } => format!(
            "that message costs {bytes} against the agent's {}-byte queue budget",
            hrdr_agent::seam::MAX_INBOX_BYTES
        ),
        hrdr_agent::InputRefused::Unavailable => "there is no agent to send to".to_string(),
        hrdr_agent::InputRefused::QueueFull => "the agent's queue is full".to_string(),
    }
}

/// Show one of `pane`'s agent's tool events, which it emitted at `at`, to the
/// file watcher, returning the changes the event settles.
fn track_watched_tool_event(
    file_watch: &mut hrdr_app::FileWatchTracker,
    pane: hrdr_app::PaneId,
    ev: &AgentEvent,
    at: Instant,
) -> Vec<hrdr_app::WatchedFileChange> {
    match ev {
        AgentEvent::ToolStart { id, name, args } => {
            file_watch.on_tool_start(pane, id, name, args, at);
            Vec::new()
        }
        AgentEvent::ToolEnd {
            id,
            name,
            result,
            ok,
        } => file_watch.on_tool_end(pane, id, name, result, *ok, at),
        _ => Vec::new(),
    }
}

/// What a cancel of `!command` #`bg_id` actually did, worded for both audiences
/// that hear it: the message on screen, and the note pushed into history —
/// `None` when the output had already reached the model and nothing was
/// stopped, so no "I cancelled it" note belongs there.
fn cancel_reply(
    outcome: Option<hrdr_tools::CancelOutcome>,
    bg_id: u64,
    command: &str,
) -> (String, Option<String>) {
    match outcome {
        // The row finished — and handed its output to the model — before the
        // cancel reached it: nothing was stopped, so the delivery stands.
        Some(hrdr_tools::CancelOutcome::AlreadyFinished(_)) => (
            format!(
                "background command #{bg_id} had already finished — its output was already \
                 delivered"
            ),
            None,
        ),
        // It had finished, but nothing had read the result yet: the cancel takes
        // that result away. Saying it was cancelled before it finished would
        // claim a subprocess was stopped that had already exited.
        Some(hrdr_tools::CancelOutcome::Cancelled(row)) if row.finished_on_its_own => (
            format!(
                "background command #{bg_id} had already finished — its output was discarded, \
                 not delivered"
            ),
            Some(format!(
                "I ran `{command}` in the shell; it had already finished by the time I cancelled \
                 it, so its output was discarded instead of reaching you."
            )),
        ),
        // Still running when the cancel arrived, so it was stopped and the
        // result it would have produced is gone. `None` is the row already
        // pruned: the process outlived its registry entry, and the cancel is
        // what the user asked for either way.
        Some(hrdr_tools::CancelOutcome::Cancelled(_)) | None => (
            format!("cancelled background command #{bg_id}"),
            Some(format!(
                "I ran `{command}` in the shell but cancelled it before it finished."
            )),
        ),
    }
}

/// Wheel over an open picker: scroll lines move the highlight (which the view
/// follows); any other event is swallowed — the modal owns the mouse.
fn selector_wheel<T>(sel: &mut Selector<T>, kind: MouseEventKind) {
    match kind {
        MouseEventKind::ScrollUp => (0..MOUSE_SCROLL_LINES).for_each(|_| sel.up()),
        MouseEventKind::ScrollDown => (0..MOUSE_SCROLL_LINES).for_each(|_| sel.down()),
        _ => {}
    }
}

#[cfg(test)]
mod e2e;

#[cfg(test)]
mod tests {
    use super::HitRect;

    /// The TUI's TODO-panel default lifetime must track the shared UI-config
    /// default (the aging logic itself is tested in `hrdr-app`).
    #[test]
    fn ttl_matches_config_default() {
        assert_eq!(5, hrdr_app::DEFAULT_TODO_TTL_TURNS);
    }

    // ---- HitRect hit-test (transcript tool-block click targeting) ----

    /// `HitRect::contains` is the sole gate for all mouse hit-testing in the
    /// TUI (tool-block expansion, sub-agent panel rows, the follow button).
    /// Verify the boundary arithmetic is correct in all four directions.
    #[test]
    fn hitrect_contains_boundary() {
        // Rectangle occupying columns 10–29, rows 5–7 (w=20, h=3).
        let r = HitRect {
            x: 10,
            y: 5,
            w: 20,
            h: 3,
        };

        // Corners and a centre cell must be inside.
        assert!(r.contains(10, 5), "top-left corner should be inside");
        assert!(
            r.contains(29, 7),
            "bottom-right corner (x+w-1, y+h-1) should be inside"
        );
        assert!(r.contains(20, 6), "centre cell should be inside");

        // Each boundary's immediate outside must be rejected.
        assert!(!r.contains(9, 5), "one col left of rect should be outside");
        assert!(!r.contains(30, 5), "x+w (exclusive) should be outside");
        assert!(!r.contains(10, 4), "one row above rect should be outside");
        assert!(!r.contains(10, 8), "y+h (exclusive) should be outside");
    }

    /// A zero-size HitRect never contains anything.
    #[test]
    fn hitrect_zero_size_never_contains() {
        let r = HitRect {
            x: 5,
            y: 5,
            w: 0,
            h: 0,
        };
        assert!(
            !r.contains(5, 5),
            "zero-size rect must never contain any cell"
        );
        assert!(!r.contains(0, 0));
    }

    // ---- /compact acts on the pane you are looking at ----

    use super::{App, Entry, EntryKind};
    use hrdr_agent::{AgentConfig, AgentEntry, AgentRegistry, MAIN_KEY, PaneId};

    /// An app with one delegated sub-agent registered, whose pane is the one on
    /// screen — the state a `/compact` typed into a sub-agent's pane runs in.
    ///
    /// The endpoint is a closed loopback port: nothing here is allowed to reach a
    /// model, and the sub-agent's history is empty, so the compaction pass returns
    /// before it would make a request.
    fn app_viewing_a_sub_agent() -> (App, u64, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let config = AgentConfig {
            base_url: "http://127.0.0.1:1/v1".to_string(),
            model: "local://test-model".parse().unwrap(),
            cwd: tmp.path().to_path_buf(),
            sandbox: hrdr_tools::SandboxMode::None,
            ..Default::default()
        };
        let ui = hrdr_app::UiConfig {
            auto_resume: false, // never pick up the developer's real sessions
            ..Default::default()
        };
        let mut app = App::new(config.clone(), ui, "logo").unwrap();

        let sub = hrdr_agent::Agent::new(config).expect("minimal sub-agent");
        let key = app.registry.next_id();
        app.registry.register(AgentEntry {
            key,
            bg_id: None,
            tool_id: None,
            label: "sub".to_string(),
            model: sub.model_name(),
            provider: Some(sub.provider_name().to_string()),
            base_url: sub.endpoint_base_url(),
            effort: None,
            auto_compact: true,
            compaction_reserved: 0,
            auto_compact_at: None,
            sandbox: hrdr_tools::SandboxMode::None,
            todos: Default::default(),
            goal: Default::default(),
            background_tasks: Default::default(),
            usage: Default::default(),
            events: hrdr_agent::event_log(),
            reasoning_open: false,
            pending_notices: Vec::new(),
            turn: hrdr_agent::TurnStats::default(),
            agent: Some(std::sync::Arc::new(tokio::sync::Mutex::new(sub))),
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
        // The pane only exists once the registry has been folded in.
        app.sync_panes();
        app.panes.focus(PaneId(key));
        assert_eq!(
            app.panes.active(),
            PaneId(key),
            "the sub-agent's pane is the one on screen"
        );
        // The cwd goes back with it: an app whose working directory has been
        // deleted saves and reads nothing like a real one.
        (app, key, tmp)
    }

    // ---- background commands keep the ticker armed ----

    /// The naming policy reaches a turn save through `App`: `Msg` takes the name
    /// from the first user turn, `Cwd` from the working directory even when a
    /// message is present. Each policy goes through `App::new` so the wiring from
    /// config to save is what is under test.
    #[tokio::test]
    async fn session_naming_policy_names_the_session() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().to_string_lossy().into_owned();
        let app_with = |policy: hrdr_agent::SessionNaming| {
            let config = AgentConfig {
                base_url: "http://127.0.0.1:1/v1".to_string(),
                model: "local://test-model".parse().unwrap(),
                cwd: tmp.path().to_path_buf(),
                sandbox: hrdr_tools::SandboxMode::None,
                session_naming: policy,
                ..Default::default()
            };
            let ui = hrdr_app::UiConfig {
                auto_resume: false,
                ..Default::default()
            };
            App::new(config, ui, "logo").unwrap()
        };

        let mut app = app_with(hrdr_agent::SessionNaming::Msg);
        app.sync_and_enqueue_turn_save(
            vec![hrdr_agent::Message::user("a message that names it")],
            cwd.clone(),
            None,
        );
        assert_eq!(
            app.state().name,
            "a message that names it",
            "a Msg-policy session is named from its first user turn"
        );

        app = app_with(hrdr_agent::SessionNaming::Cwd);
        app.sync_and_enqueue_turn_save(
            vec![hrdr_agent::Message::user("a message that would name it")],
            cwd.clone(),
            None,
        );
        assert_eq!(
            app.state().name,
            hrdr_agent::default_session_name(&cwd),
            "a Cwd-policy session is named after its directory"
        );
    }

    /// A running detached command arms the ticker, and so does an entry whose
    /// report is still owed — the wake from the ticker is what runs
    /// `maybe_deliver_background`, so without the second half a completion landing
    /// between the draw and the select waits for a keypress. Owed covers the
    /// steered continuation too: its row has `done` cleared while an earlier answer
    /// is unread. A cancelled entry arms nothing.
    #[tokio::test]
    async fn spinner_live_covers_running_and_undelivered_background_work() {
        let (app, _key, _tmp) = app_viewing_a_sub_agent();
        assert!(!app.spinner_live(), "nothing is running");

        app.background_tasks
            .lock()
            .unwrap()
            .push(hrdr_tools::BackgroundTask {
                id: 1,
                kind: hrdr_tools::BackgroundKind::Command,
                label: "shell: cargo test".to_string(),
                ..Default::default()
            });
        assert!(
            app.spinner_live(),
            "a running command keeps the ticker armed"
        );

        {
            let mut tasks = app.background_tasks.lock().unwrap();
            tasks[0].done = true;
            tasks[0].result = Some("ok".to_string());
        }
        assert!(
            app.spinner_live(),
            "an undelivered result keeps the ticker armed"
        );

        {
            let mut tasks = app.background_tasks.lock().unwrap();
            tasks[0].delivered = true;
        }
        assert!(!app.spinner_live(), "delivered and idle: the ticker rests");

        {
            let mut tasks = app.background_tasks.lock().unwrap();
            tasks[0].delivered = false;
            tasks[0].done = false;
            tasks[0].cancelled = false;
            // A steered continuation: the row is a sub-agent running again, with
            // the earlier stretch's report still unread.
            tasks[0].kind = hrdr_tools::BackgroundKind::Task;
            tasks[0].result = Some("second stretch".to_string());
        }
        assert!(
            app.spinner_live(),
            "an owed report arms the ticker even while the next stretch runs"
        );

        {
            let mut tasks = app.background_tasks.lock().unwrap();
            tasks[0].delivered = false;
            tasks[0].cancelled = true;
        }
        assert!(!app.spinner_live(), "a cancelled sub-agent arms nothing");
    }

    #[tokio::test]
    async fn runtime_reload_restyles_warm_theme_picker_and_completion() {
        use hrdr_app::CommandHost;
        // The themes dir follows `XDG_CONFIG_HOME`, which the e2e harness swaps
        // for a private root while it runs; hold the same guard, or a parallel
        // e2e test moves the dir between writing these themes and completing
        // them.
        let _config_home = super::e2e::isolated_data_home();
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = AgentConfig {
            model: "local://test-model".parse().unwrap(),
            cwd: tmp.path().to_path_buf(),
            sandbox: hrdr_tools::SandboxMode::None,
            unix_style_paths: false,
            ..Default::default()
        };
        let ui = hrdr_app::UiConfig {
            auto_resume: false,
            ..Default::default()
        };
        let mut app = App::new(cfg.clone(), ui.clone(), "logo").unwrap();
        let dir = hrdr_app::user_themes_dir().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["style-reload-a", "style-reload-b"] {
            std::fs::write(
                dir.join(format!("{name}.toml")),
                hrdr_app::BUILTIN_THEMES[0].1,
            )
            .unwrap();
        }
        super::commands::TuiHost {
            app: &mut app,
            from_hub: false,
            hub_error: None,
        }
        .begin_theme_selector();
        let sel = app.theme_selector.as_mut().unwrap();
        for c in "style-reload".chars() {
            sel.push_char(c);
        }
        sel.down();
        let spec = sel.current().unwrap().spec.clone();
        app.editor.set_content("/theme style-reload-b");
        assert_eq!(
            app.active_completions().unwrap().items[0].description,
            hrdr_agent::display_dir_with_style(&dir, false)
        );
        for style in [true, false] {
            cfg.unix_style_paths = style;
            app.apply_runtime_config(&cfg, &ui);
            let sel = app.theme_selector.as_ref().unwrap();
            assert_eq!(sel.filter, "style-reload");
            assert_eq!(sel.selected, 1);
            assert_eq!(sel.current().unwrap().spec, spec);
            assert_eq!(
                sel.current().unwrap().source,
                hrdr_agent::display_dir_with_style(&dir, style)
            );
            assert_eq!(
                app.active_completions().unwrap().items[0].description,
                hrdr_agent::display_dir_with_style(&dir, style)
            );
        }
    }

    #[tokio::test]
    async fn runtime_reload_restyles_warm_command_picker_without_rediscovery() {
        use hrdr_app::CommandHost;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(".hrdr");
        let commands = root.join("commands");
        let skills = root.join("skills");
        let shadowed = tmp.path().join(".claude").join("skills");
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::write(commands.join("style-reload.md"), "Body").unwrap();
        let description = r"Keep description\with/slashes";
        std::fs::write(
            commands.join("described.md"),
            format!("---\ndescription: {description}\n---\nBody"),
        )
        .unwrap();
        for dir in [&skills, &shadowed] {
            let base = dir.join("group").join("style-reload");
            std::fs::create_dir_all(&base).unwrap();
            std::fs::write(
                base.join("SKILL.md"),
                "---\nname: style-reload\ndescription: skill description\n---\nBody",
            )
            .unwrap();
        }
        let invalid = skills.join("broken");
        std::fs::create_dir_all(&invalid).unwrap();
        std::fs::write(invalid.join("SKILL.md"), "Invalid").unwrap();
        let mut cfg = AgentConfig {
            model: "local://test-model".parse().unwrap(),
            cwd: tmp.path().to_path_buf(),
            sandbox: hrdr_tools::SandboxMode::None,
            unix_style_paths: false,
            ..Default::default()
        };
        let ui = hrdr_app::UiConfig {
            auto_resume: false,
            ..Default::default()
        };
        let mut app = App::new(cfg.clone(), ui.clone(), "logo").unwrap();
        super::commands::TuiHost {
            app: &mut app,
            from_hub: false,
            hub_error: None,
        }
        .begin_command_selector();
        app.editor.set_content(":described");
        assert_eq!(
            app.active_completions().unwrap().items,
            vec![super::completion::CompletionItem::from((
                ":described".into(),
                description.into()
            ))]
        );
        let sel = app.command_selector.as_mut().unwrap();
        let initial = sel.rows().cloned().collect::<Vec<_>>();
        for c in "style-reload".chars() {
            sel.push_char(c);
        }
        sel.down();
        sel.down();
        assert_eq!(sel.current().unwrap().source_path.as_ref(), Some(&shadowed));
        // A warm picker must restyle its snapshot, not scan the disk again.
        std::fs::write(commands.join("late-arrival.md"), "Late").unwrap();
        for style in [true, false] {
            cfg.unix_style_paths = style;
            app.apply_runtime_config(&cfg, &ui);
            let sel = app.command_selector.as_mut().unwrap();
            assert_eq!(sel.filter, "style-reload");
            assert_eq!(sel.selected, 2);
            assert_eq!(sel.current().unwrap().source_path.as_ref(), Some(&shadowed));
            while !sel.filter.is_empty() {
                sel.backspace();
            }
            let rows = sel.rows().collect::<Vec<_>>();
            assert_eq!(rows.len(), initial.len());
            for (row, original) in rows.iter().zip(&initial) {
                assert_eq!(row.source_path, original.source_path);
                assert_eq!(row.name, original.name);
                assert_eq!(row.description, original.description);
                assert_eq!(row.kind, original.kind);
                assert_eq!(
                    row.source,
                    hrdr_agent::display_discovery_source(
                        &original.source,
                        original.source_path.as_deref(),
                        style
                    )
                );
            }
            let command = rows
                .iter()
                .find(|r| r.name == "style-reload" && r.kind == hrdr_app::PromptEntryKind::Command)
                .unwrap();
            assert_eq!(
                command.detail(),
                hrdr_agent::display_dir_with_style(&commands, style)
            );
            let broken = rows.iter().find(|r| r.name == "broken").unwrap();
            assert_eq!(broken.source_path.as_ref(), Some(&invalid.join("SKILL.md")));
            assert_eq!(
                broken.source,
                hrdr_agent::display_dir_with_style(&invalid.join("SKILL.md"), style)
            );
            let query = hrdr_agent::display_dir_with_style(&shadowed, style);
            for c in query.chars() {
                sel.push_char(c);
            }
            assert_eq!(sel.rows().count(), 1, "refreshed source haystack: {query}");
            assert_eq!(sel.current().unwrap().source_path.as_ref(), Some(&shadowed));
            while !sel.filter.is_empty() {
                sel.backspace();
            }
            for c in "style-reload".chars() {
                sel.push_char(c);
            }
            sel.down();
            sel.down();
            assert_eq!(
                app.active_completions().unwrap().items,
                vec![super::completion::CompletionItem::from((
                    ":described".into(),
                    description.into()
                ))]
            );
        }
    }

    /// The live sub-agent retention window is the ordinary purge setting, and a
    /// reload has to re-resolve it: the next settle, and the keep set the sweep is
    /// handed, must not keep the value the process started with.
    #[tokio::test]
    async fn a_reload_reresolves_the_live_subagent_retention_window() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = AgentConfig {
            model: "local://test-model".parse().unwrap(),
            cwd: tmp.path().to_path_buf(),
            sandbox: hrdr_tools::SandboxMode::None,
            ..Default::default()
        };
        let ui = hrdr_app::UiConfig {
            auto_resume: false,
            ..Default::default()
        };
        let mut app = App::new(cfg.clone(), ui.clone(), "logo").unwrap();
        assert_eq!(
            app.registry.retention_window(),
            std::time::Duration::from_secs(hrdr_agent::DEFAULT_RETENTION_SUBAGENT_PURGE_AFTER),
            "startup resolves the window from the config"
        );

        cfg.retention_subagent_purge_after = Some(1234);
        app.apply_runtime_config(&cfg, &ui);
        assert_eq!(
            app.registry.retention_window(),
            std::time::Duration::from_secs(1234),
            "a reload moves the live window with the file"
        );

        cfg.retention_subagent_purge_after = Some(0);
        app.apply_runtime_config(&cfg, &ui);
        assert_eq!(
            app.registry.retention_window(),
            std::time::Duration::MAX,
            "`0` means never release, through the same reload"
        );
    }

    /// The finished-command window is the ordinary purge setting too, and a
    /// reload has to re-resolve it: the agent prunes a retained `/background`
    /// row by the window the registry carries, so an edit must land there.
    #[tokio::test]
    async fn a_reload_reresolves_the_finished_command_window() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = AgentConfig {
            model: "local://test-model".parse().unwrap(),
            cwd: tmp.path().to_path_buf(),
            sandbox: hrdr_tools::SandboxMode::None,
            ..Default::default()
        };
        let ui = hrdr_app::UiConfig {
            auto_resume: false,
            ..Default::default()
        };
        let mut app = App::new(cfg.clone(), ui.clone(), "logo").unwrap();
        assert_eq!(
            app.registry.command_retention_window(),
            std::time::Duration::from_secs(hrdr_agent::DEFAULT_RETENTION_COMMAND_PURGE_AFTER),
            "startup resolves the window from the config"
        );

        cfg.retention_command_purge_after = Some(1234);
        app.apply_runtime_config(&cfg, &ui);
        assert_eq!(
            app.registry.command_retention_window(),
            std::time::Duration::from_secs(1234),
            "a reload moves the window with the file"
        );

        cfg.retention_command_purge_after = Some(0);
        app.apply_runtime_config(&cfg, &ui);
        assert_eq!(
            app.registry.command_retention_window(),
            std::time::Duration::MAX,
            "`0` means never prune the row, through the same reload"
        );
    }

    #[tokio::test]
    async fn a_runtime_config_reload_preserves_cli_ui_overrides() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = AgentConfig {
            model: "local://test-model".parse().unwrap(),
            cwd: tmp.path().to_path_buf(),
            sandbox: hrdr_tools::SandboxMode::None,
            ..Default::default()
        };
        let ui_overrides = hrdr_app::UiLaunchOverrides {
            bell: Some(false),
            thinking: Some(true),
            icons: Some("ascii".to_string()),
            glyph_mode: Some("ascii".to_string()),
            color: Some("16".to_string()),
            statusbar: Some("wrap".to_string()),
            statusbar_renderer: Some("native".to_string()),
            statusline_command: Some("my-cli-bar".to_string()),
            statusline_interval_secs: Some(7),
            todo_ttl: Some(2),
            todo_panel_max_items: Some(3),
            ..Default::default()
        };
        let mut startup_ui = hrdr_app::UiConfig {
            auto_resume: false,
            ..Default::default()
        };
        ui_overrides.apply(&mut startup_ui);
        let mut app = App::new(cfg.clone(), startup_ui, "logo").unwrap();
        app.set_launch_overrides(hrdr_app::LaunchOverrides {
            ui: ui_overrides,
            ..Default::default()
        });

        // Reload a `UiConfig` that contradicts every CLI override.
        let reloaded_ui = hrdr_app::UiConfig {
            bell: true,
            thinking: false,
            icons: Some("nerd".to_string()),
            glyph_mode: Some("unicode".to_string()),
            color: Some("always".to_string()),
            statusbar: Some("none".to_string()),
            statusbar_renderer: Some("hudr".to_string()),
            statusline_command: Some("file-bar".to_string()),
            statusline_interval_secs: 30,
            todo_ttl: 99,
            todo_panel_max_items: 12,
            ..Default::default()
        };
        app.apply_runtime_config(&cfg, &reloaded_ui);

        assert!(!app.bell, "--no-bell must survive reload");
        assert!(app.thinking, "--thinking must survive reload");
        assert_eq!(app.todo_ttl, 2, "--todo-ttl must survive reload");
        assert_eq!(
            app.todo_panel_max_items, 3,
            "--todo-panel-max-items must survive reload"
        );
        assert_eq!(app.statusbar_mode, hrdr_app::StatusBarMode::Wrap);
        assert_eq!(app.statusbar_renderer, hrdr_app::StatusBarRenderer::Native);
        assert_eq!(app.status_line.command(), Some("my-cli-bar"));
        assert_eq!(
            app.status_line.interval(),
            std::time::Duration::from_secs(7)
        );
        assert_eq!(app.glyphs, hrdr_app::Glyphs::Ascii);
        assert_eq!(app.color_depth, hrdr_app::ColorDepth::Ansi16);
        assert_eq!(app.icon_mode, hjkl_icons::IconMode::Ascii);
    }

    #[tokio::test]
    async fn a_runtime_config_reload_preserves_an_empty_statusline_command_override() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = AgentConfig {
            model: "local://test-model".parse().unwrap(),
            cwd: tmp.path().to_path_buf(),
            sandbox: hrdr_tools::SandboxMode::None,
            ..Default::default()
        };
        let ui_overrides = hrdr_app::UiLaunchOverrides {
            statusline_command: Some(String::new()),
            ..Default::default()
        };
        let mut startup_ui = hrdr_app::UiConfig {
            auto_resume: false,
            statusline_command: Some("hudr".to_string()),
            ..Default::default()
        };
        ui_overrides.apply(&mut startup_ui);
        let mut app = App::new(cfg.clone(), startup_ui, "logo").unwrap();
        assert!(!app.status_line.active());
        app.set_launch_overrides(hrdr_app::LaunchOverrides {
            ui: ui_overrides,
            ..Default::default()
        });

        let reloaded_ui = hrdr_app::UiConfig {
            statusline_command: Some("hudr".to_string()),
            ..Default::default()
        };
        app.apply_runtime_config(&cfg, &reloaded_ui);

        assert!(
            !app.status_line.active(),
            "`--statusline-command ''` must keep the built-in bar after reload"
        );
    }

    #[test]
    fn pruning_main_does_not_clear_sub_agent_tool_expansion() {
        let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
        // The same provider call id on both panes — a backend numbering ids
        // per request — still names two entries, each with its own state.
        let call = || {
            Entry::now(EntryKind::Tool {
                id: "shared-tool-id".to_string(),
                name: "shell".to_string(),
                args: "{}".to_string(),
                result: String::new(),
                ok: true,
                done: true,
            })
        };
        let sub = call().id();
        app.scrollback = 1;
        app.active_tool_groups_mut().insert(sub);
        app.panes.main_mut().append_transcript(call());

        app.prune_scrollback();

        assert!(app.active_tool_group_is_open(sub));
    }

    #[test]
    fn prune_and_clear_remove_evicted_tool_expansion_state() {
        let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
        app.scrollback = 1;
        let evicted = Entry::now(EntryKind::Tool {
            id: "evicted-tool".to_string(),
            name: "shell".to_string(),
            args: "{}".to_string(),
            result: String::new(),
            ok: true,
            done: true,
        });
        let id = evicted.id();
        app.panes.main_mut().append_transcript(evicted);
        app.tool_groups.entry(PaneId::MAIN).or_default().insert(id);
        app.prune_scrollback();
        assert!(
            !app.tool_groups
                .get(&PaneId::MAIN)
                .is_some_and(|groups| groups.contains(&id))
        );

        app.active_tool_groups_mut().insert(id);
        app.clear_transcript();
        assert!(app.tool_groups.is_empty());
        assert!(app.open_entries.is_empty());
    }

    /// That agent's latest `(prompt, completion)` context reading.
    fn usage_last(live: &AgentRegistry, key: u64) -> Option<(u32, u32)> {
        live.with(|v| v.iter().find(|e| e.key == key).and_then(|e| e.usage.last()))
    }

    /// Compacting a sub-agent's pane is that agent working, so its pane is the one
    /// that shows busy and its gauge is the one updated. Keyed to `MAIN_KEY`
    /// regardless, the main conversation showed as working while a sub-agent
    /// summarized, and the main gauge was the one reset.
    #[tokio::test]
    async fn compacting_a_sub_agent_pane_runs_that_panes_clock() {
        let (mut app, key, _tmp) = app_viewing_a_sub_agent();
        let live = app.registry.clone();
        live.update(MAIN_KEY, |e| e.usage.set_last(Some((100, 5))));
        live.update(key, |e| e.usage.set_last(Some((200, 7))));

        app.spawn_compaction(None);
        assert!(
            live.is_running(key),
            "the summarized pane is the one whose clock runs"
        );
        assert!(
            !live.is_running(MAIN_KEY),
            "the main conversation is not the one working"
        );

        // What the compaction task reports back when it lands.
        app.on_turn_msg(TurnMsg::Compacted(
            PaneId(key),
            Ok(hrdr_agent::CompactionReport {
                reason: hrdr_agent::CompactionReason::UserRequested,
                before: 10,
                after: 3,
                context_after: 42,
                prompt_tokens: 0,
                cached_prompt_tokens: None,
                output_tokens: 0,
                cost_usd: None,
                stage: hrdr_agent::ShrinkStage::Full,
                attempts: 1,
            }),
        ));
        assert!(
            !live.is_running(key),
            "the clock stops on the pane it started on"
        );
        assert_eq!(
            usage_last(&live, key),
            Some((42, 0)),
            "the gauge shows the context the summary left, not the pre-compaction reading — and not zero"
        );
        assert_eq!(
            usage_last(&live, MAIN_KEY),
            Some((100, 5)),
            "the main conversation's context reading is untouched"
        );

        // A no-op compaction (nothing to summarize) leaves the reading alone:
        // nothing changed, so it is still accurate.
        app.on_turn_msg(TurnMsg::Compacted(
            PaneId(key),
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
        assert_eq!(
            usage_last(&live, key),
            Some((42, 0)),
            "a nothing-to-do pass keeps the existing reading"
        );
    }

    #[tokio::test]
    async fn switch_events_and_report_stay_with_the_originating_pane() {
        let (mut app, key, _tmp) = app_viewing_a_sub_agent();
        app.registry
            .update(MAIN_KEY, |entry| entry.usage.set_last(Some((100, 5))));
        app.on_turn_msg(TurnMsg::SwitchEvent(
            PaneId(key),
            AgentEvent::Usage {
                prompt_tokens: 30,
                completion_tokens: 7,
                decode_ms: 10,
                cached_prompt_tokens: Some(4),
                cache_creation_tokens: None,
                reasoning_tokens: None,
                cost_usd: None,
                session_cost_usd: None,
                cost_partial: false,
                rate_limits: None,
                quota: None,
            },
        ));
        assert_eq!(usage_last(&app.registry, key), Some((30, 7)));
        assert_eq!(usage_last(&app.registry, MAIN_KEY), Some((100, 5)));

        app.on_turn_msg(TurnMsg::Identity(
            PaneId(key),
            "local://after-switch".parse().unwrap(),
            None,
            Some(1_000),
            Some(hrdr_agent::CompactionReport {
                reason: hrdr_agent::CompactionReason::ModelSwitch,
                before: 10,
                after: 2,
                context_after: 44,
                prompt_tokens: 30,
                cached_prompt_tokens: Some(4),
                output_tokens: 7,
                cost_usd: None,
                stage: hrdr_agent::ShrinkStage::Full,
                attempts: 1,
            }),
        ));
        assert_eq!(usage_last(&app.registry, key), Some((44, 0)));
        assert_eq!(usage_last(&app.registry, MAIN_KEY), Some((100, 5)));
        assert_eq!(
            app.panes.pane_for(key).unwrap().state().model,
            "local://after-switch".parse().unwrap()
        );

        app.set_pane_context_window(PaneId(key), Some(9_999));
        app.on_turn_msg(TurnMsg::Identity(
            PaneId(key),
            "local://unknown-window".parse().unwrap(),
            None,
            None,
            None,
        ));
        assert_eq!(
            app.registry.usage(key).unwrap().context_window,
            None,
            "an unknown incoming window clears stale pane and registry chrome"
        );
        assert_eq!(
            app.panes
                .pane_for(key)
                .unwrap()
                .state()
                .usage
                .context_window,
            None
        );
    }

    /// A main-agent `Usage` event counted onto the registry after the frame's
    /// sync survives a chrome write: the write starts from the entry's usage, not
    /// the pane's copy from that sync.
    #[tokio::test]
    async fn a_chrome_write_keeps_the_usage_counted_since_the_last_sync() {
        let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
        app.sync_panes();
        app.registry.record(
            MAIN_KEY,
            &AgentEvent::Usage {
                prompt_tokens: 30,
                completion_tokens: 7,
                decode_ms: 10,
                cached_prompt_tokens: Some(4),
                cache_creation_tokens: Some(2),
                reasoning_tokens: None,
                cost_usd: Some(0.25),
                session_cost_usd: Some(1.5),
                cost_partial: false,
                rate_limits: None,
                quota: None,
            },
        );
        app.set_pane_context_window(PaneId::MAIN, Some(9_999));

        let usage = app.registry.usage(MAIN_KEY).unwrap();
        assert_eq!((usage.tokens_in, usage.tokens_out), (30, 7));
        assert_eq!(usage.last(), Some((30, 7)));
        assert_eq!((usage.cache_read_tokens, usage.cache_write_tokens), (4, 2));
        assert_eq!(usage.own_cost_usd, 0.25);
        assert_eq!(usage.cost_usd, 1.5);
        assert_eq!(usage.context_window, Some(9_999), "the write itself lands");
        assert_eq!(
            app.panes.main().state().usage,
            usage,
            "the pane shows what the entry holds"
        );
    }

    // ---- the status-line payload carries the viewed pane's own figures ----

    /// The payload's `quota` is the active pane's own provider report, so a
    /// custom status line describes the agent being viewed rather than a fixed
    /// one — a sub-agent on a rate-limited provider shows its windows.
    #[test]
    fn the_statusline_payload_carries_the_active_panes_quota() {
        let (mut app, key, _tmp) = app_viewing_a_sub_agent();
        app.registry.update(key, |entry| {
            entry.usage.rate_limits = Some(hrdr_agent::RateLimits {
                input_tokens: Some(hrdr_agent::RateLimitBucket {
                    limit: 20_000,
                    remaining: 5_000,
                    reset_in_seconds: Some(600),
                }),
                ..Default::default()
            });
        });
        app.sync_panes();

        let payload: serde_json::Value =
            serde_json::from_str(&super::statusline::payload_for(&app)).expect("valid JSON");
        let quota = payload["quota"].as_object().expect("a quota map");
        assert_eq!(quota.len(), 1, "{quota:?}");
        let bucket = &quota["input-tokens"];
        assert_eq!(bucket["remaining_fraction"].as_f64(), Some(0.25));
        assert_eq!(bucket["reset_in_seconds"].as_u64(), Some(600));
    }

    /// A provider/model switch clears the previous endpoint's quota: the report
    /// belongs to the endpoint that answered, so an OpenAI/Codex pane must not
    /// keep emitting the Anthropic account it just left.
    #[test]
    fn an_identity_switch_clears_the_previous_endpoints_quota() {
        let (mut app, key, _tmp) = app_viewing_a_sub_agent();
        app.registry.update(key, |entry| {
            entry.usage.rate_limits = Some(hrdr_agent::RateLimits {
                input_tokens: Some(hrdr_agent::RateLimitBucket {
                    limit: 20_000,
                    remaining: 5_000,
                    reset_in_seconds: Some(600),
                }),
                ..Default::default()
            });
            entry.usage.quota = Some(std::sync::Arc::new(hrdr_app::QuotaReport {
                source: hrdr_app::UsageSource::ResponseHeaders,
                received_at: 0,
                tier: Some("plus".to_string()),
                pools: vec![hrdr_app::QuotaPool {
                    id: "codex".to_string(),
                    label: None,
                    description: None,
                    url: None,
                    state: Some(hrdr_app::QuotaPoolState::Available),
                    meters: vec![hrdr_app::QuotaMeter {
                        id: "primary".to_string(),
                        used_pct: Some(25.0),
                        ..Default::default()
                    }],
                }],
            }));
        });
        app.sync_panes();
        let payload: serde_json::Value =
            serde_json::from_str(&super::statusline::payload_for(&app)).expect("valid JSON");
        assert!(
            payload.get("quota").is_some(),
            "the pane starts on a reporting endpoint: {payload}"
        );

        app.on_turn_msg(TurnMsg::Identity(
            PaneId(key),
            "local://switched".parse().unwrap(),
            None,
            Some(1_000),
            None,
        ));

        assert_eq!(
            app.registry.usage(key).unwrap().rate_limits,
            None,
            "the registry drops the old endpoint's report"
        );
        assert_eq!(
            app.panes.active_pane().state().usage.rate_limits,
            None,
            "and so does the pane the status line is built from"
        );
        assert_eq!(
            app.registry.usage(key).unwrap().quota,
            None,
            "the registry drops the old account's plan windows"
        );
        assert_eq!(
            app.panes.active_pane().state().usage.quota,
            None,
            "and so does the pane"
        );
        let payload: serde_json::Value =
            serde_json::from_str(&super::statusline::payload_for(&app)).expect("valid JSON");
        assert!(
            payload.get("quota").is_none(),
            "a switched pane reports no quota until its new endpoint does: {payload}"
        );
    }

    /// When several panes on one provider were refused, its `/usage` card takes
    /// the newest refusal, whichever pane met it — not the last pane walked; and
    /// the agents' `agent_usage` cache follows the cards.
    #[test]
    fn a_providers_card_takes_its_newest_refusal_whichever_pane_met_it() {
        let refusal = |limit: &str, received_at: u64| {
            Some(std::sync::Arc::new(hrdr_app::QuotaReport {
                source: hrdr_app::UsageSource::TooManyRequests,
                received_at,
                tier: None,
                pools: vec![hrdr_app::QuotaPool {
                    id: limit.to_string(),
                    label: None,
                    description: None,
                    url: None,
                    state: Some(hrdr_app::QuotaPoolState::Exhausted),
                    meters: vec![hrdr_app::QuotaMeter {
                        id: limit.to_string(),
                        used_pct: Some(100.0),
                        ..Default::default()
                    }],
                }],
            }))
        };
        let metered_go = || hrdr_app::ProviderUsageSnapshot {
            provider: "go".to_string(),
            auth_kind: hrdr_app::ProviderAuthKind::ApiKey,
            billing: hrdr_app::ProviderBilling::Metered,
            weekly: hrdr_app::PeriodTotals::default(),
            monthly: hrdr_app::PeriodTotals::default(),
            source: hrdr_app::UsageSource::None,
            fetched_at: None,
            error: None,
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        };
        let card_pools = |app: &App| -> Vec<String> {
            match &app.provider_usage_for("go").expect("a go card").billing {
                hrdr_app::ProviderBilling::Subscription { pools, .. } => {
                    pools.iter().map(|p| p.id.clone()).collect()
                }
                other => panic!("a refusal card: {other:?}"),
            }
        };
        // The sub-agent is the focused pane; the main one is walked after it.
        for (main_at, sub_at, newest) in [(100, 200, "5_hour"), (200, 100, "weekly")] {
            let (mut app, key, _tmp) = app_viewing_a_sub_agent();
            app.registry.update(hrdr_agent::MAIN_KEY, |entry| {
                entry.provider = Some("go".to_string());
                entry.usage.quota = refusal("weekly", main_at);
            });
            app.registry.update(key, |entry| {
                entry.provider = Some("go".to_string());
                entry.usage.quota = refusal("5_hour", sub_at);
            });
            app.sync_panes();
            app.on_turn_msg(TurnMsg::ProviderUsageRefreshed(vec![metered_go()]));
            assert_eq!(
                card_pools(&app),
                [newest],
                "main at {main_at}, sub at {sub_at}"
            );
        }

        // The agents' `agent_usage` cache follows the cards: a landed refresh
        // stores them with when they were collected, and a refusal between
        // refreshes replaces them without moving that time.
        let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
        assert_eq!(app.provider_usage_cache.load(), None, "nothing collected");
        app.on_turn_msg(TurnMsg::ProviderUsageRefreshed(vec![metered_go()]));
        let stored = app
            .provider_usage_cache
            .load()
            .expect("the refresh reached the cache");
        assert_eq!(stored.cards, app.provider_usage);
        let report = refusal("5_hour", stored.collected_at + 60);
        app.registry.update(hrdr_agent::MAIN_KEY, |entry| {
            entry.provider = Some("go".to_string());
            entry.usage.quota = report.clone();
        });
        app.apply_event(AgentEvent::Quota(report));
        assert_eq!(card_pools(&app), ["5_hour"]);
        let updated = app.provider_usage_cache.load().expect("still cached");
        assert_eq!(
            updated.cards, app.provider_usage,
            "the refusal reached the cache"
        );
        assert_ne!(updated.cards, stored.cards);
        assert_eq!(updated.collected_at, stored.collected_at);
    }

    /// A pane whose endpoint reported no quota leaves `quota` out of the
    /// document entirely: an empty map would read as every window spent.
    #[test]
    fn the_statusline_payload_has_no_quota_without_a_provider_report() {
        let (app, _key, _tmp) = app_viewing_a_sub_agent();
        assert_eq!(app.panes.active_pane().state().usage.rate_limits, None);

        let payload: serde_json::Value =
            serde_json::from_str(&super::statusline::payload_for(&app)).expect("valid JSON");
        assert!(payload.get("quota").is_none(), "{payload}");
        assert_eq!(payload["product"], "hrdr", "the document was still built");
    }

    #[tokio::test]
    async fn switch_compaction_autosave_reads_the_authoritative_agent_history() {
        let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
        let compacted = {
            let mut agent = app.agent.lock().await;
            let mut compacted = agent.messages_owned();
            let mut summary = compacted[0].clone();
            summary.content = Some("compacted history".to_string());
            summary.origin =
                hrdr_agent::MessageOrigin::Summary(hrdr_agent::CompactionReason::ModelSwitch);
            compacted.push(summary);
            agent.set_messages(compacted.clone());
            compacted
        };
        assert_ne!(app.state().messages.len(), compacted.len());

        app.on_turn_msg(TurnMsg::Identity(
            PaneId::MAIN,
            "local://after-switch".parse().unwrap(),
            None,
            Some(1_000),
            Some(hrdr_agent::CompactionReport {
                reason: hrdr_agent::CompactionReason::ModelSwitch,
                before: 10,
                after: 2,
                context_after: 44,
                prompt_tokens: 30,
                cached_prompt_tokens: None,
                output_tokens: 7,
                cost_usd: None,
                stage: hrdr_agent::ShrinkStage::Full,
                attempts: 1,
            }),
        ));
        app.on_turn_msg(TurnMsg::SwitchComplete(
            PaneId::MAIN,
            0,
            hrdr_app::SwitchCompletion {
                succeeded: true,
                usage_emitted: false,
                history_changed: true,
                stayed_on: None,
            },
        ));
        assert_eq!(app.state().messages.len(), compacted.len());
        assert_eq!(
            app.state().messages[1].content.as_deref(),
            Some("compacted history")
        );
    }

    // ---- EventSender: bounded, coalescing UI event sink ----

    use super::{AgentEvent, EventSender, TurnMsg};
    use tokio::sync::mpsc;

    /// Canonical, order-preserving fold of an event stream: adjacent streaming
    /// deltas of the same kind (and, for tool output, the same call id) merge
    /// into one concatenated token; every other event is an opaque marker. Two
    /// streams with equal canonical forms render identically (each delta is a
    /// `push_str`), so this is the yardstick for "coalescing lost nothing".
    fn canon(evs: &[AgentEvent]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for ev in evs {
            let (tag, text): (String, Option<&str>) = match ev {
                AgentEvent::Text(t) => ("T".to_string(), Some(t)),
                AgentEvent::Reasoning(t) => ("R".to_string(), Some(t)),
                AgentEvent::ToolOutput { id, chunk } => (format!("O:{id}"), Some(chunk)),
                AgentEvent::ToolStart { id, .. } => (format!("start:{id}"), None),
                AgentEvent::ToolEnd { id, ok, .. } => (format!("end:{id}:{ok}"), None),
                other => (format!("{other:?}"), None),
            };
            match text {
                // A same-kind delta right behind us: fold into it.
                Some(t)
                    if out
                        .last()
                        .is_some_and(|p| p.starts_with(&format!("{tag}="))) =>
                {
                    out.last_mut().unwrap().push_str(t);
                }
                Some(t) => out.push(format!("{tag}={t}")),
                None => out.push(tag),
            }
        }
        out
    }

    fn text(s: &str) -> AgentEvent {
        AgentEvent::Text(s.to_string())
    }
    fn reasoning(s: &str) -> AgentEvent {
        AgentEvent::Reasoning(s.to_string())
    }
    fn tool_out(id: &str, s: &str) -> AgentEvent {
        AgentEvent::ToolOutput {
            id: id.to_string(),
            chunk: s.to_string(),
        }
    }

    /// A fast producer streaming into a sink whose consumer isn't draining must
    /// never let the channel exceed its capacity — the whole point of bounding.
    /// Control events (tool start/end) interleaved with the flood must still be
    /// retained (in the sink's backlog), never dropped.
    #[tokio::test]
    async fn event_sender_never_exceeds_channel_capacity() {
        const CAP: usize = 4;
        let (tx, mut rx) = mpsc::channel::<TurnMsg>(CAP);
        let mut sender = EventSender::new(tx);

        // 5000 events, no consumer draining. The channel must stay <= CAP the
        // whole time; the overflow lives in the coalescing backlog.
        for i in 0..5000u32 {
            if i % 500 == 0 {
                sender.send(AgentEvent::ToolStart {
                    id: i.to_string(),
                    name: "x".to_string(),
                    args: String::new(),
                });
            } else {
                sender.send(text("tok "));
            }
            assert!(
                rx.len() <= CAP,
                "channel held {} items, over cap {CAP}",
                rx.len()
            );
        }

        // Nothing was lost: drain everything (channel + flushed backlog) and
        // confirm every ToolStart survived.
        tokio::spawn(async move { sender.drain().await });
        let mut starts = 0;
        while let Some(TurnMsg::Event(ev)) = rx.recv().await {
            if matches!(ev, AgentEvent::ToolStart { .. }) {
                starts += 1;
            }
        }
        assert_eq!(starts, 10, "a ToolStart was dropped under backpressure");
    }

    /// Coalescing must be invisible: the drained stream, folded canonically,
    /// must equal the input folded canonically — same content, same order —
    /// while actually reducing the message count (proving it engaged).
    #[tokio::test]
    async fn event_sender_coalescing_preserves_content_and_order() {
        let input = vec![
            text("Hello, "),
            text("world"),
            reasoning("think"),
            reasoning("ing"),
            AgentEvent::ToolStart {
                id: "1".to_string(),
                name: "sh".to_string(),
                args: String::new(),
            },
            tool_out("1", "aa"),
            tool_out("1", "bb"),
            AgentEvent::ToolEnd {
                id: "1".to_string(),
                name: "sh".to_string(),
                result: "done".to_string(),
                ok: true,
            },
            // A different tool id must NOT coalesce with the previous output.
            tool_out("2", "zz"),
            text("bye"),
        ];

        // A tiny channel forces the backlog to build, so coalescing engages.
        let (tx, mut rx) = mpsc::channel::<TurnMsg>(2);
        let mut sender = EventSender::new(tx);
        for ev in &input {
            sender.send(ev.clone());
        }
        tokio::spawn(async move { sender.drain().await });

        let mut got = Vec::new();
        while let Some(TurnMsg::Event(ev)) = rx.recv().await {
            got.push(ev);
        }

        assert_eq!(
            canon(&got),
            canon(&input),
            "coalesced stream renders differently than the original"
        );
        assert!(
            got.len() < input.len(),
            "coalescing did not engage (got {} vs input {})",
            got.len(),
            input.len()
        );
    }

    /// Shutdown while a producer is blocked on capacity must not deadlock: once
    /// the receiver is dropped, `drain` (which awaits `send`) must return
    /// promptly with the backlog abandoned, not hang forever.
    #[tokio::test]
    async fn event_sender_drain_does_not_deadlock_after_receiver_drop() {
        let (tx, rx) = mpsc::channel::<TurnMsg>(1);
        let mut sender = EventSender::new(tx);

        // Fill the channel and pile more into the backlog.
        sender.send(text("a")); // -> channel
        sender.send(text("b")); // -> backlog (channel full)
        sender.send(AgentEvent::ToolEnd {
            id: "1".to_string(),
            name: "sh".to_string(),
            result: String::new(),
            ok: true,
        }); // -> backlog

        // "Shutdown": the render loop is gone.
        drop(rx);

        // drain must observe the closed channel and return, not block.
        tokio::time::timeout(std::time::Duration::from_secs(2), sender.drain())
            .await
            .expect("drain deadlocked after the receiver was dropped");
    }

    #[tokio::test]
    async fn session_snapshot_tracks_turn_in_progress_and_active_background_tasks() {
        let (mut app, _key, _tmp) = app_viewing_a_sub_agent();

        // Populate background tasks: one running command, one running task, one done, one cancelled.
        {
            let mut tasks = app.background_tasks.lock().unwrap();
            tasks.push(hrdr_tools::BackgroundTask {
                id: 11,
                kind: hrdr_tools::BackgroundKind::Command,
                command_type: hrdr_tools::ShellCommandType::Watch,
                label: "ci build".to_string(),
                log: "building…\nmake: *** [all] Error 1\n".to_string(),
                done: false,
                cancelled: false,
                ..Default::default()
            });
            tasks.push(hrdr_tools::BackgroundTask {
                id: 12,
                kind: hrdr_tools::BackgroundKind::Task,
                label: "reviewer".to_string(),
                done: false,
                cancelled: false,
                ..Default::default()
            });
            tasks.push(hrdr_tools::BackgroundTask {
                id: 13,
                kind: hrdr_tools::BackgroundKind::Task,
                label: "already done".to_string(),
                done: true,
                cancelled: false,
                ..Default::default()
            });
            tasks.push(hrdr_tools::BackgroundTask {
                id: 14,
                kind: hrdr_tools::BackgroundKind::Cron,
                label: "cancelled cron".to_string(),
                done: false,
                cancelled: true,
                ..Default::default()
            });
        }

        // Busy state: simulate an active main turn and persist mid-turn.
        app.turn_handle = Some(tokio::spawn(async {}));
        let msgs = vec![hrdr_agent::Message::user("hello")];
        app.persist_mid_turn(&msgs);
        assert!(app.state().turn_in_progress);
        assert_eq!(
            app.state().active_background_tasks,
            vec![
                hrdr_agent::PersistedBackgroundTask {
                    id: 11,
                    kind: "command".to_string(),
                    label: "ci build".to_string(),
                    command_type: Some("watch".to_string()),
                    last_log: Some("make: *** [all] Error 1".to_string()),
                },
                hrdr_agent::PersistedBackgroundTask {
                    id: 12,
                    kind: "task".to_string(),
                    label: "reviewer".to_string(),
                    command_type: None,
                    last_log: None,
                },
            ]
        );

        // A run the loaded session already carries survives the save — the
        // registry is empty here, because this process has spawned nothing.
        let loaded = hrdr_agent::PersistedSubagentRun {
            spawn_bg_id: 3,
            label: "loaded run".to_string(),
            transcript_dir: _tmp.path().join("subagents/loaded"),
            transcript_stem: "002-loaded".to_string(),
            ..Default::default()
        };
        // Same stem as the run spawned below, in a different dir: it is a
        // different run, so the two must not be folded into one.
        let loaded_twin = hrdr_agent::PersistedSubagentRun {
            spawn_bg_id: 4,
            label: "reviewer".to_string(),
            transcript_dir: _tmp.path().join("subagents/loaded"),
            transcript_stem: "000-reviewer".to_string(),
            ..Default::default()
        };
        app.state_mut().subagent_runs = vec![loaded.clone(), loaded_twin.clone()];
        app.persist_mid_turn(&msgs);
        assert!(
            app.registry.subagent_runs().is_empty(),
            "nothing was spawned in this process, so nothing is in the registry"
        );
        assert_eq!(
            app.state().subagent_runs,
            vec![loaded.clone(), loaded_twin.clone()],
            "a run read back from the session file is not dropped by the next save"
        );

        // A run spawned after the load lands in the session beside it.
        let spawned = hrdr_agent::PersistedSubagentRun {
            spawn_bg_id: 1,
            label: "reviewer".to_string(),
            transcript_dir: _tmp.path().join("subagents/spawned"),
            transcript_stem: "000-reviewer".to_string(),
            ..Default::default()
        };
        app.registry.record_subagent_run(spawned.clone());
        app.persist_mid_turn(&msgs);
        assert_eq!(
            app.state().subagent_runs,
            vec![loaded, loaded_twin, spawned],
            "the registry's run is folded in, the loaded ones kept, and the same \
             stem in another dir is not mistaken for the same run"
        );

        // Idle state: clear the turn handle and mark background tasks done, then autosave.
        if let Some(handle) = app.turn_handle.take() {
            let _ = handle.await;
        }
        {
            let mut tasks = app.background_tasks.lock().unwrap();
            for t in tasks.iter_mut() {
                t.done = true;
            }
        }
        app.autosave();
        app.await_saves().await.expect("autosave should succeed");
        assert!(!app.state().turn_in_progress);
        assert!(app.state().active_background_tasks.is_empty());
    }

    /// The quit path's save really writes the clean-shutdown marker to the file:
    /// a resume must not report the background work that exit stopped as lost to
    /// a crash. Asserts the file read back from disk, not just the in-memory flag.
    #[tokio::test]
    async fn graceful_exit_writes_the_clean_shutdown_marker_to_disk() {
        // The session file lives under `XDG_DATA_HOME`, which the e2e harness
        // swaps for a private root while it runs; hold the same guard, or a
        // parallel e2e test moves the root between `save_on_graceful_exit` and
        // `session_file_path` below.
        let _data_home = super::e2e::isolated_data_home();
        let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
        {
            let mut tasks = app.background_tasks.lock().unwrap();
            tasks.push(hrdr_tools::BackgroundTask {
                id: 21,
                kind: hrdr_tools::BackgroundKind::Command,
                command_type: hrdr_tools::ShellCommandType::Watch,
                label: "ci build".to_string(),
                log: "make: *** [all] Error 1\n".to_string(),
                ..Default::default()
            });
        }
        let msgs = vec![hrdr_agent::Message::user("watch ci")];
        app.persist_mid_turn(&msgs);
        app.await_saves()
            .await
            .expect("mid-turn save should succeed");
        assert!(
            !app.state().clean_shutdown,
            "a live session is not shut down"
        );
        assert_eq!(app.state().active_background_tasks.len(), 1);

        // A run recorded this process must survive the graceful save: only the
        // ordinary save folds the pointer list into the session.
        app.registry
            .record_subagent_run(hrdr_agent::PersistedSubagentRun {
                label: "review the diff".to_string(),
                transcript_dir: std::path::PathBuf::from("/tmp/sessions/subagents/x"),
                transcript_stem: "003-review".to_string(),
                ..Default::default()
            });

        app.save_on_graceful_exit()
            .await
            .expect("graceful exit save should succeed");
        assert!(app.exit_save_errors.is_empty());

        assert!(app.state().clean_shutdown);
        assert!(app.state().active_background_tasks.is_empty());
        assert!(
            app.background_tasks.lock().unwrap().is_empty(),
            "the exit aborted the background work before recording the shutdown"
        );
        let id = app.state().id.clone().expect("the session was saved");
        let path = hrdr_app::session_file_path(&app.current_cwd(), &id);
        let on_disk = hrdr_app::Session::load_path(&path, app.unix_style_paths())
            .expect("the graceful save is readable on disk right after save_on_graceful_exit");
        assert!(on_disk.state.clean_shutdown, "the marker is in the file");
        assert!(on_disk.state.active_background_tasks.is_empty());
        assert!(
            on_disk
                .state
                .subagent_runs
                .iter()
                .any(|run| run.transcript_stem == "003-review"),
            "the graceful save still folds this process's sub-agent pointers: {:?}",
            on_disk.state.subagent_runs
        );

        // A resume of that file reports nothing: nothing was lost.
        let restored = on_disk.state.restored();
        assert!(
            !restored
                .transcript
                .iter()
                .any(|e| matches!(e.kind, EntryKind::Notice(_))),
            "{:?}",
            restored.transcript
        );
        assert!(
            restored
                .messages
                .iter()
                .all(|m| m.origin != hrdr_agent::MessageOrigin::Nudge)
        );
    }

    #[tokio::test]
    async fn await_saves_returns_ok_when_queued_saves_succeed() {
        let _data_home = super::e2e::isolated_data_home();
        let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
        app.persist_mid_turn(&[hrdr_agent::Message::user("first snapshot")]);
        app.persist_mid_turn(&[hrdr_agent::Message::user("second snapshot")]);

        app.await_saves()
            .await
            .expect("all queued saves should succeed");

        assert!(!app.save_in_flight);
        assert!(app.pending_save.is_none());
        assert!(app.session_save_error.is_none());

        let id = app.state().id.clone().expect("session id was assigned");
        let path = hrdr_app::session_file_path(&app.current_cwd(), &id);
        let on_disk = hrdr_app::Session::load_path(&path, app.unix_style_paths())
            .expect("the saved session is immediately readable after await_saves");
        assert_eq!(
            on_disk
                .state
                .messages
                .last()
                .and_then(|m| m.content.as_deref()),
            Some("second snapshot")
        );
    }

    #[tokio::test]
    async fn await_saves_surfaces_errors_when_queued_saves_fail() {
        let _data_home = super::e2e::isolated_data_home();
        let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
        let cwd = app.current_cwd();
        let id = "unwritable-save-target";
        app.state_mut().id = Some(id.into());
        let path = hrdr_app::session_file_path(&cwd, id);
        std::fs::create_dir_all(&path).unwrap();

        app.persist_mid_turn(&[hrdr_agent::Message::user("first attempt")]);
        assert!(app.save_in_flight);
        app.persist_mid_turn(&[hrdr_agent::Message::user("second attempt")]);
        assert!(app.pending_save.is_some());

        let errors = app
            .await_saves()
            .await
            .expect_err("failed queued saves must be surfaced");
        assert_eq!(
            errors.len(),
            2,
            "both the in-flight and promoted pending save failed: {errors:?}"
        );
        assert!(!app.save_in_flight);
        assert!(app.pending_save.is_none());
        assert!(app.session_save_error.is_some());
    }

    #[tokio::test]
    async fn graceful_exit_reports_a_failed_clean_shutdown_marker_write() {
        let _data_home = super::e2e::isolated_data_home();
        let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
        let msgs = vec![hrdr_agent::Message::user("save before failure")];
        app.persist_mid_turn(&msgs);
        app.await_saves()
            .await
            .expect("initial save should succeed");

        let id = app.state().id.clone().expect("session id was assigned");
        let path = hrdr_app::session_file_path(&app.current_cwd(), &id);
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir_all(&path).unwrap();

        let errors = app
            .save_on_graceful_exit()
            .await
            .expect_err("graceful exit must report failed marker write");
        assert_eq!(app.exit_save_errors, errors);
        assert!(
            errors
                .iter()
                .any(|err| err.contains("clean-shutdown marker")),
            "expected clean-shutdown marker failure in {errors:?}"
        );
    }

    /// `/clear` starts a new session, whose sub-agent dir is new and holds none
    /// of the old session's runs. Neither the registry's copy of the old runs nor
    /// the session's may survive into it.
    #[tokio::test]
    async fn clear_drops_the_subagent_runs_from_the_registry_and_the_session() {
        let (mut app, _key, tmp) = app_viewing_a_sub_agent();
        let run = hrdr_agent::PersistedSubagentRun {
            spawn_bg_id: 1,
            label: "sub-task".to_string(),
            transcript_dir: tmp.path().join("subagents/old"),
            transcript_stem: "000-sub-task".to_string(),
            ..Default::default()
        };
        app.registry.record_subagent_run(run.clone());
        app.state_mut().subagent_runs = vec![run];

        app.clear_all();

        assert!(
            app.registry.subagent_runs().is_empty(),
            "the session just left spawned no run of the new one"
        );
        assert!(
            app.state().subagent_runs.is_empty(),
            "and its pointers are not written into the new session either"
        );
    }

    /// `/resume` adoption replaces the registry's run list with the adopted
    /// session's: the pointers of the session just left name a different dir and
    /// its own `000-` stems, so merging them into the adopted file would save
    /// runs that session never had.
    #[tokio::test]
    async fn adopting_a_session_replaces_the_registrys_subagent_runs() {
        let (mut app, _key, tmp) = app_viewing_a_sub_agent();
        let run = |dir: &str, stem: &str, spawn_bg_id: u64| hrdr_agent::PersistedSubagentRun {
            spawn_bg_id,
            label: stem.to_string(),
            transcript_dir: tmp.path().join(dir),
            transcript_stem: stem.to_string(),
            ..Default::default()
        };
        let outgoing = run("subagents/left", "000-left", 1);
        app.registry.record_subagent_run(outgoing.clone());
        app.state_mut().subagent_runs = vec![outgoing];

        let adopted = run("subagents/adopted", "000-adopted", 2);
        let state = hrdr_app::SessionState {
            // The session's own identity wins on adoption; matching it here keeps
            // the provider switch (a different concern) out of this test.
            model: app.state().model.clone(),
            messages: vec![hrdr_agent::Message::user("resumed")],
            subagent_runs: vec![adopted.clone()],
            ..Default::default()
        };
        app.adopt_state_inner(state, None, false, false);

        assert_eq!(
            app.registry.subagent_runs(),
            vec![adopted.clone()],
            "only the adopted session's runs are in the registry"
        );
        assert_eq!(
            app.state().subagent_runs,
            vec![adopted],
            "and the adopted session's own list is what a save would write"
        );
    }

    /// A resume seeds the session's spend counters — the total and the floor
    /// mark — before the adopted session's transcript attaches, so the first
    /// `cost` line it writes counts on from its own total, never from the
    /// session it replaced.
    #[tokio::test]
    async fn a_resumed_sessions_first_cost_line_counts_on_from_its_own_total() {
        let _data_home = super::e2e::isolated_data_home();
        let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
        // The session being left spent more, part of it on an unpriced model.
        app.registry.seed_session_spend(2.0, true);
        let state = hrdr_app::SessionState {
            model: app.state().model.clone(),
            usage: hrdr_agent::AgentUsage {
                cost_usd: 0.25,
                ..Default::default()
            },
            ..Default::default()
        };
        app.adopt_state_inner(state, Some("resumed-cost".to_string()), false, false);

        // One priced call, accounted the way `Agent::account_usage` does it.
        let total = {
            let agent = app.agent.lock().await;
            let total = agent.session_cost() + 0.5;
            agent.set_session_cost(total);
            total
        };
        app.registry.record(
            hrdr_agent::MAIN_KEY,
            &hrdr_agent::AgentEvent::Usage {
                prompt_tokens: 100,
                completion_tokens: 10,
                decode_ms: 0,
                cached_prompt_tokens: None,
                cache_creation_tokens: None,
                reasoning_tokens: None,
                cost_usd: Some(0.5),
                session_cost_usd: Some(total),
                cost_partial: false,
                rate_limits: None,
                quota: None,
            },
        );

        let jsonl = hrdr_app::session_transcript_path(&app.current_cwd(), "resumed-cost");
        assert_eq!(
            hrdr_app::read_transcript_tail(&jsonl, 0).unwrap().cost,
            Some(hrdr_agent::TranscriptCost::from_usd(0.75, false)),
            "the adopted session's total plus the call, and not a floor"
        );
    }

    /// Resuming a session seeds its id counter above every id the file
    /// carries — here a dead background task's, the highest of all kinds — and
    /// the next save writes the counter back, so ids never repeat across a
    /// resume.
    #[tokio::test]
    async fn a_resumed_session_mints_ids_above_every_persisted_id() {
        let (mut app, _key, _tmp) = app_viewing_a_sub_agent();
        let state = hrdr_app::SessionState {
            model: app.state().model.clone(),
            messages: vec![hrdr_agent::Message::user("resumed")],
            last_id: 20,
            subagent_runs: vec![hrdr_agent::PersistedSubagentRun {
                spawn_bg_id: 35,
                ..Default::default()
            }],
            active_background_tasks: vec![hrdr_agent::PersistedBackgroundTask {
                id: 3_000,
                kind: "command".to_string(),
                label: "ci".to_string(),
                command_type: None,
                last_log: None,
            }],
            ..Default::default()
        };
        app.adopt_state_inner(state, None, false, false);

        let next = app.registry.next_id();
        assert!(
            next > 3_000,
            "the next id is above every persisted one, not a reuse of an old one: {next}"
        );
        app.clear_turn_in_progress();
        assert_eq!(
            app.state().last_id,
            next,
            "the counter's high-water mark is what the next save writes"
        );
    }

    /// Todos and crons mint from the session's counter, which a resume seeds
    /// above every persisted id, so a new one never takes an id the file
    /// already gave to something else — of its own kind or another.
    #[tokio::test]
    async fn after_a_resume_a_new_todo_or_cron_shares_no_id_with_anything_on_record() {
        let (mut app, _key, tmp) = app_viewing_a_sub_agent();
        // Ids of every kind from one session's counter, each list's own highest
        // below the file's highest (a background command's), so minting from
        // any one list would reuse an id on record.
        let state = hrdr_app::SessionState {
            model: app.state().model.clone(),
            messages: vec![hrdr_agent::Message::user("resumed")],
            todos: vec![hrdr_tools::TodoItem {
                content: "carry on".to_string(),
                id: 5,
                status: "pending".to_string(),
                evidence: None,
                waits_on: None,
            }],
            subagent_runs: vec![hrdr_agent::PersistedSubagentRun {
                spawn_bg_id: 8,
                ..Default::default()
            }],
            crons: vec![hrdr_tools::CronItem {
                id: 7,
                schedule: "*/30 * * * *".to_string(),
                content: "check CI".to_string(),
            }],
            active_background_tasks: vec![hrdr_agent::PersistedBackgroundTask {
                id: 10,
                kind: "command".to_string(),
                label: "ci".to_string(),
                command_type: None,
                last_log: None,
            }],
            ..Default::default()
        };
        app.adopt_state_inner(state, None, false, false);

        // The main agent's own lists, minting from the session's counter as its
        // tools do (`Agent::new` points the agent's context at its registry's).
        let (todos, crons) = app
            .with_agent(|a| (a.todos(), a.crons()))
            .expect("the agent is free");
        let ctx = hrdr_tools::ToolContext {
            ids: app.registry.ids(),
            todos,
            crons,
            ..hrdr_tools::ToolContext::new(tmp.path())
        };
        use hrdr_tools::Tool;
        hrdr_tools::TodoCreateTool
            .execute(
                serde_json::json!({"items": [
                    {"content": "carry on", "status": "in_progress"},
                    {"content": "a new step", "status": "pending"}
                ]}),
                &ctx,
            )
            .await
            .expect("the todo call lands");
        hrdr_tools::CronCreateTool
            .execute(
                serde_json::json!({"schedule": "0 9 * * *", "content": "standup"}),
                &ctx,
            )
            .await
            .expect("the cron is set");

        let todo_ids: Vec<u64> = ctx.todos.lock().unwrap().iter().map(|t| t.id).collect();
        assert_eq!(todo_ids[0], 5, "the resumed todo keeps its id");
        let fresh = [todo_ids[1], ctx.crons.lock().unwrap().last().unwrap().id];
        assert!(
            fresh.iter().all(|id| *id > 10),
            "a new todo and cron each mint above every persisted id: {fresh:?}"
        );
        assert!(
            fresh[0] != fresh[1],
            "and never share one with each other: {fresh:?}"
        );
    }

    /// **A cancel reply is worded for what the cancel actually did.** The TUI
    /// built this choice inline and nothing pinned it, so the difference
    /// between a stopped process, a result the cancel took away, and an output
    /// the model had already read could drift unnoticed.
    #[test]
    fn a_cancel_reply_says_what_the_cancel_actually_did() {
        let (message, note) = super::cancel_reply(
            Some(hrdr_tools::CancelOutcome::Cancelled(
                hrdr_tools::CancelledBackground {
                    kind: hrdr_tools::BackgroundKind::Command,
                    finished_on_its_own: true,
                },
            )),
            7,
            "cargo test",
        );
        assert_eq!(
            message,
            "background command #7 had already finished — its output was discarded, not delivered",
            "a result the cancel took is described as discarded, not as a stopped process"
        );
        assert_eq!(
            note.as_deref(),
            Some(
                "I ran `cargo test` in the shell; it had already finished by the time I \
                 cancelled it, so its output was discarded instead of reaching you."
            ),
            "the model is told its output never arrives"
        );

        let (message, note) = super::cancel_reply(
            Some(hrdr_tools::CancelOutcome::Cancelled(
                hrdr_tools::CancelledBackground {
                    kind: hrdr_tools::BackgroundKind::Command,
                    finished_on_its_own: false,
                },
            )),
            7,
            "cargo test",
        );
        assert_eq!(message, "cancelled background command #7");
        assert_eq!(
            note.as_deref(),
            Some("I ran `cargo test` in the shell but cancelled it before it finished."),
            "a stopped command is described as stopped"
        );

        let (message, note) = super::cancel_reply(
            Some(hrdr_tools::CancelOutcome::AlreadyFinished(
                hrdr_tools::FinishedBackground {
                    kind: hrdr_tools::BackgroundKind::Command,
                    cancelled: false,
                },
            )),
            7,
            "cargo test",
        );
        assert_eq!(
            message,
            "background command #7 had already finished — its output was already delivered"
        );
        assert_eq!(note, None, "the delivery stands, so no note belongs there");

        let (message, note) = super::cancel_reply(None, 7, "cargo test");
        assert_eq!(
            message, "cancelled background command #7",
            "a pruned row is still the cancel the user asked for"
        );
        assert!(note.is_some(), "and the model is told it did not finish");
    }
}
