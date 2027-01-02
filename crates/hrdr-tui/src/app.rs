//! The `App` struct and the wiring of its modules; the event loop is in `tui.rs`.

use std::collections::HashMap;
use std::sync::atomic::{
    AtomicBool,
    AtomicU8,
    AtomicU64,
    Ordering,
};
use std::sync::{
    Arc,
    Mutex,
};
use std::time::{
    Instant,
    SystemTime,
};

use anyhow::Result;
use crossterm::event::{
    KeyCode,
    KeyEvent,
    KeyModifiers,
};
use hjkl_clipboard::Clipboard;
use hjkl_holler::HollerBus;
use hrdr_agent::{
    Agent,
    AgentConfig,
    AgentEvent,
    Todo,
};
use hrdr_editor::TuiEditorEngine;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::theme::Theme;

mod activity_list;
pub(crate) mod ask;
mod commands;
mod completion;
use completion::CompletionKind;
mod activity;
mod alerts;
mod compaction;
mod config_reload;
mod diff_popup;
mod file_watch;
mod hub;
mod idle_nudge;
mod input;
mod interrupt;
mod jail_resume;
mod keys;
mod main_session;
mod messaging;
mod messaging_tools;
mod model_theme;
mod mouse;
mod panes;
mod rebirth;
mod selector;
mod send;
mod session;
mod session_name;
mod startup;
pub(crate) mod statusline;
mod title;
mod transcript;
mod turn;
mod turn_events;
mod turn_msg;
mod turn_retry;
pub(crate) mod types;
mod user_shell;
mod util;
mod workspace;

pub(crate) use activity::{
    LISTENING_TICK,
    TickRate,
};
#[cfg(test)]
pub(crate) use alerts::ERROR_TOAST_COOLDOWN;
use file_watch::track_watched_tool_event;
#[cfg(test)]
use input::MAX_PASTE_CHARS;
pub(crate) use turn_msg::{
    ChatGptEvent,
    RoundCursor,
    SessionLaunchAck,
    SessionSubmitAck,
    TurnMsg,
};
use turn_msg::{
    EventSender,
    TUI_EVENT_CAP,
};
pub(crate) use types::{
    Action,
    BrowserPage,
    CancelOutcome,
    ChatGptPage,
    HitRect,
    HubDisconnectState,
    LoginModal,
    MouseSelection,
    NoticePopup,
    PanelScroll,
    PendingJailedResume,
    PopupKind,
    SelectionArea,
    SelectionSpan,
    StashedDraft,
    UserShell,
    UserShellCancelOutcome,
};
#[cfg(test)]
use user_shell::cancel_reply;

pub(crate) use ask::AskModal;
pub(crate) use completion::Completions;
use hrdr_agent::display_dir_with_style;
use hrdr_app::git_branch;
pub(crate) use selector::{
    CommandSelector,
    EffortSelector,
    LoginProviderSelector,
    ModelSelector,
    Selector,
    SessionSelector,
    ThemeSelector,
    command_selector,
    effort_selector,
    login_provider_selector,
    model_selector,
    session_selector,
    theme_selector,
};
// Re-exported so the `tui` driver module (which owns the event loop + terminal)
// can reach these terminal-facing helpers.
pub(crate) use util::{
    draft_for_editor,
    draft_from_editor,
    run_editor,
};

// The display-mode enums live in the shared `hrdr-app` core so every frontend
// resolve/persist these settings identically.
pub(crate) use hrdr_app::LayoutStyle;
pub(crate) use hrdr_app::StatusBarMode;
pub(crate) use hrdr_app::StatusBarRenderer;

// The transcript item model + its representation-independent queries
// (search/count/export) live in the shared `hrdr-app` core.
use hrdr_agent::EntryId;
pub(crate) use hrdr_app::{
    DisplayEntry,
    Entry,
    EntryKind,
};

pub(crate) struct App {
    agent: hrdr_agent::AgentHandle,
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
    active_subagent_identity: Option<(u64, hrdr_agent::ChildTranscriptDir, hrdr_agent::SubagentId)>,
    /// Shared cell for the sub-agent transcript dir, handed to the agent config
    /// and refreshed whenever the session id is assigned (see
    /// [`Self::refresh_subagent_dir`]).
    subagent_dir: Arc<std::sync::Mutex<Option<hrdr_agent::ChildTranscriptDir>>>,
    /// The session store every session file this app reads, writes, lists or
    /// resumes is rooted at (the local default sessions directory in production).
    pub(crate) sessions: hrdr_app::SessionStore,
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
    /// The queued snapshots of sessions left by `/new` while an earlier save was
    /// being written, which go to disk before `pending_save`.
    left_saves: Vec<session::LeftSave>,
    /// The session that the save being written belongs to.
    saving_id: Option<String>,
    /// The open-lock of a session that `/new` left while its last save was being
    /// written, held until that is done.
    left_lock: Option<hrdr_app::SessionLock>,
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
    /// The theme the config (or a launch flag) names — what the screen shows
    /// when following a model's theme selects nothing. `None` = the default.
    pub(crate) theme_spec: Option<String>,
    /// Whether the focused agent's model picks the theme (`follow_model_theme`);
    /// a manual `/theme` pick clears it for the session.
    pub(crate) follow_model_theme: bool,
    /// A manual `/theme` pick stopped a running follow for this session: a
    /// config reload keeps it off, whatever the file says. Never set by a pick
    /// in a session that was not following.
    pub(crate) follow_model_theme_stopped: bool,
    /// `[model_themes]` overrides consulted while following.
    pub(crate) model_themes: std::collections::BTreeMap<String, String>,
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
    /// Whether the status row wears the block's blank row above and below it.
    /// `false` (the default) sits it flush against the input box and the bottom
    /// of the screen.
    pub(crate) statusline_padded: bool,
    /// The transcript layout style: `Comfy` (the default) wears a blank pad
    /// row above and below every block, `Compact` drops every blank vertical
    /// pad row so more text fits on screen at once.
    pub(crate) layout: LayoutStyle,
    /// hrdr's `[hudr]` table, layered over hudr's own config file by hudr,
    /// shared in an `Arc` so cloning it for every frame's render facts costs
    /// nothing.
    pub(crate) hudr_overrides: Option<Arc<toml::Value>>,
    /// The embedded hudr bar's current render, cached by everything that
    /// decides the row: the payload, the width, hrdr's `[hudr]` table, the
    /// frame's glyph and colour decisions, the jail state and hudr's config
    /// files.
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
    /// The launch's `read_only` (a profile may set it): a reloaded config file
    /// does not carry it, and restart advice resolves the mode a restart would
    /// run through `effective_sandbox` with this value.
    launch_read_only: bool,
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
    /// How many switches have made their completion poster and not yet reported
    /// [`TurnMsg::SwitchComplete`]: a resume checks this, not only its own
    /// adoption switch, because any switch still unsettled may be about to
    /// adopt (or have adopted) an identity the registry entry already names.
    switches_in_flight: AtomicU64,
    /// Last-seen stamp of the config file, for hot-reload polling: what
    /// [`hrdr_app::file_stamp`] reports — the path it resolves to, its
    /// modified time and its byte length. The resolved path is what notices a
    /// linked config file swapped for another with the same time and length.
    config_stamp: (Option<std::path::PathBuf>, Option<SystemTime>, Option<u64>),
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
    /// Selected row in the completion popup (slash command or `@file`). Back to
    /// the first when the input changes ([`Self::active_completions`]).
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
    /// overrides this for individual activity sections. Reasoning blocks are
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
    /// The theme a `/theme` preview replaced, kept while one is on screen —
    /// restored on Esc (and while no row matches the picker's filter).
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
    /// This machine's ChatGPT sign-ins; `None` with no directory to keep them.
    pub(crate) chatgpt: Option<hrdr_agent::chatgpt_sign_in::ChatGptSignIn>,
    /// Whether the active ChatGPT account may use its plan. Kept so that drawing
    /// a frame reads no file.
    pub(crate) chatgpt_plan_use: Option<bool>,
    /// A model switch onto the plan under way: its token, the account's name
    /// and the model.
    pub(crate) chatgpt_switch: Option<(u64, String, hrdr_agent::ModelRef)>,
    /// The launch `openai` key is from the config or `$HRDR_API_KEY`: nothing
    /// saved or in `openai`'s own settings would give it again.
    pub(crate) openai_config_key: bool,
    /// The running user `!command`, if any — Esc cancels it.
    pub(crate) user_shell: Option<UserShell>,
    /// A delivered `!command`'s note was still queued for the agent, so the
    /// session is saved again once it has landed.
    pub(crate) user_shell_save_owed: bool,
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
    /// A transcript chunk whose block should be pulled to the top of the
    /// viewport at the next draw. Set when an activity section or thought block
    /// is expanded or collapsed: the row count changes under the reader, and
    /// `scroll_offset` is measured from the bottom, so the block would otherwise
    /// jump.
    pub(crate) pending_scroll_entry: Option<crate::ui::ChunkTarget>,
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
    /// The pane and turn generation of the compaction that `turn_handle` belongs
    /// to; `None` for a model turn, so cancelling it does not emit an unmatched `TurnEnd`.
    compaction_turn: Option<(hrdr_app::PaneId, u64)>,
    /// A turn task aborted on the quit path, kept so the event loop can `await`
    /// its termination — which drops the task's future and releases the agent
    /// lock — *before* the final autosave. Without this, that save races the
    /// runtime's async teardown of the aborted task: `autosave`'s `try_lock`
    /// can still see the lock held and skip, dropping the in-progress turn.
    quit_reap: Option<interrupt::ReapHandle>,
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
    /// Max scroll offset (rows from bottom to the very top) from the last draw;
    /// lets `Home` jump to the top and bound scrolling.
    pub(crate) max_scroll: usize,
    /// Shared TODO list updated live by the todo tools.
    pub(crate) todos: Arc<Mutex<Vec<Todo>>>,
    /// Shared goal updated live by the goal tools (persisted with the
    /// session so a resume keeps the standing intention).
    pub(crate) goal: Arc<Mutex<Option<hrdr_agent::Goal>>>,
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
    /// The interactive frontend's rebirth hook, attached to the main agent and
    /// stored on the registry. Kept so a rebuilt agent (`force_jail_agent`)
    /// retains the same channel.
    rebirth_hook: hrdr_tools::RebirthHook,
    /// A rebirth request received from the hook and waiting for the driver to
    /// answer it. Set by `on_turn_msg(TurnMsg::Rebirth)`, taken by `run_loop`.
    pending_rebirth_request: Option<hrdr_tools::RebirthRequest>,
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
    /// waits out [`alerts::ERROR_TOAST_COOLDOWN`] and then raises a single toast.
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
    /// Queued `ask` requests awaiting a user answer (or abort/flush
    /// cancellation), mirrored from the host's ask events. The front of it is
    /// the ask the page shows; a queued question stays here until the user
    /// answers or dismisses it, with or without a turn in flight.
    pub(crate) pending_asks: Arc<Mutex<std::collections::VecDeque<hrdr_agent::PendingAsk>>>,
    /// Pulsed with `notify_one()` whenever the session pump pushes a request
    /// into [`Self::pending_asks`], so [`Self::interrupt_and_flush`] wakes even
    /// while the event loop's `select!` is suspended.
    ask_arrived: Arc<tokio::sync::Notify>,
    /// The attached main session host and its event pump.
    pub(crate) main_session: Option<main_session::MainSession>,
    /// Monotonic generation of the attached main session; events from an older
    /// host are dropped.
    session_generation: u64,
    /// View state for the open `ask` page, built from the front of
    /// [`Self::pending_asks`]: a queued question waiting for the user, or a
    /// blocking approval whose tool call is waiting for its answer.
    pub(crate) ask: Option<AskModal>,
    /// Clickable screen rects for each visible row of the open `ask` page
    /// (model options plus the fixed "Chat about this" row) → 0-based row index,
    /// replaced every painted frame and cleared on close or too-small frames.
    pub(crate) ask_hits: Vec<(HitRect, usize)>,
    /// Clickable screen rects for each visible activity chunk → its target,
    /// set during draw. A click anywhere on an activity section (its summary
    /// or any of its rendered children) toggles the whole section; a click on a
    /// folded thought toggles that entry.
    pub(crate) tool_hits: Vec<(HitRect, crate::ui::ChunkTarget)>,
    /// Activity sections the reader opened (keyed by pane and head entry id).
    /// While a section is open its thoughts and calls render in full below its
    /// summary; a click on the summary or any of its calls toggles it.
    /// Session-lifetime view state — never persisted.
    pub(crate) tool_groups: HashMap<hrdr_app::PaneId, std::collections::HashSet<EntryId>>,
    /// Entries the reader opened to show their folded detail — a hidden
    /// thought's body — keyed by stable entry identity so pruning cannot
    /// retarget an open entry.
    pub(crate) open_entries: std::collections::HashSet<EntryId>,
    /// The row of a listed activity section the keyboard cursor is on, when the
    /// reader opened or walked a list with the mouse. Any key outside the list
    /// drops it (see [`Self::activity_list_key`]).
    pub(crate) activity_cursor: Option<activity_list::ActivityListCursor>,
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
    /// Idle-wait nudge timer and its next poll instant. Tracked by the frontend
    /// (not `Agent`) because it exists only while no turn is running; reads
    /// `self.cfg.idle_nudge_timeout_secs` live so config reloads apply.
    idle_nudge: hrdr_agent::IdleNudgeTracker,
    idle_nudge_deadline: Option<Instant>,
    /// The failed turns in a row and when the next try is due.
    turn_retry: turn_retry::TurnRetry,
    /// Clickable screen rects for the live panels that close the transcript (the
    /// agent switcher's rows, the TODO list's "finished" row) → what a click on
    /// each one does. They scroll with the transcript, so the frame recomputes
    /// them every draw, exactly like [`Self::tool_hits`].
    pub(crate) row_hits: Vec<(HitRect, crate::ui::RowHit)>,
    /// Screen rects of the live panels on screen → which panel each one is, set
    /// during draw. A wheel notch over one scrolls that panel's own list instead
    /// of the transcript.
    pub(crate) panel_hits: Vec<(HitRect, crate::ui::PanelId)>,
    /// Per-panel scroll state, by [`crate::ui::PanelId::index`]: a panel the
    /// reader has not scrolled follows its active row.
    pub(crate) panel_scroll: [PanelScroll; crate::ui::PanelId::COUNT],
    /// The sticky excerpt band's screen row → the message clicking it jumps to
    /// (see `pending_goto`). `None` while the band is hidden: following the
    /// newest output, or no user message scrolled wholly above the viewport.
    pub(crate) sticky_hit: Option<(HitRect, usize)>,
    /// Where each user message sits in the framed transcript, from the last
    /// draw — what `Shift+Up`/`Shift+Down` resolve their jump against.
    pub(crate) user_marks: Vec<crate::ui::UserMark>,
    /// Screen rect of the transcript, set during draw: the region a drag may
    /// select from, and the frame the selected text is read back out of.
    pub(crate) transcript_rect: HitRect,
    /// Screen rect of the transcript's scrollbar strip, set during draw: a click
    /// or drag on one of its rows scrolls to that position in the session.
    pub(crate) scrollbar_rect: HitRect,
    /// Whether the left button went down on the scrollbar and is dragging its
    /// position with the pointer.
    pub(crate) scrollbar_dragging: bool,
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
    /// A resume of a conversation held in jail, waiting for the interactive
    /// default-stay-jailed confirmation. Holds the opened, locked session until
    /// the next key answers.
    pub(crate) pending_jailed_resume: Option<PendingJailedResume>,
    // ---- live inference stats (for the loader above the input) ----
    /// When the current thinking block started (for the "Thought:" footer).
    tx: mpsc::Sender<TurnMsg>,
    /// The task forwarding the main agent's message wake into `tx`; kept so a
    /// forced jail can abort the previous forwarder before spawning its own.
    main_wake_task: Option<JoinHandle<()>>,
    pub(crate) rx: Option<mpsc::Receiver<TurnMsg>>,
    pub(crate) hub_client: Option<hrdr_agent::hub::HubClientHandle>,
    hub_forwarder: Option<hub::HubForwarderGuard>,
    /// Generation of the current hub connection; bumped on every local connect
    /// and disconnect so stale deferred `HubDisconnect` events are ignored.
    hub_generation: u64,
    /// One-shot deferred disconnect for the hub-originated `/remote-control off`.
    pending_hub_disconnect: Option<HubDisconnectState>,
    /// What the hub client was last told about this session, for dedupe.
    hub_synced: Option<hub::HubSnapshot>,
    /// The open ask queue the hub was last told about, for dedupe: every
    /// question open on the session is answerable from the hub, so the hub
    /// draws the whole queue and not only the page's front.
    hub_asks_synced: Option<Vec<hrdr_agent::hub::HubOpenAsk>>,
    /// The link state seen on the previous frame, so a link that comes back
    /// re-states the status (`App::sync_hub_queued`).
    hub_link_status: Option<hrdr_agent::hub::HubConnectionStatus>,
    /// True when a hub connect was deferred until startup auto-resume settles.
    deferred_hub_connect: bool,
    /// Notices from the startup MCP connect held while startup auto-resume is
    /// pending or in flight, or an adoption switch runs, so they land after the
    /// resumed transcript instead of being replaced by it. Flushed once by
    /// [`Self::run_deferred_startup_work`].
    deferred_mcp_notices: Vec<String>,
    /// Counts the times the main agent was replaced, so what a replaced one's
    /// task posted is told from the current agent's.
    agent_generation: u64,
    pub(crate) should_quit: bool,
    /// Set by a turn task that *caught* a tool panic: the process-global panic
    /// hook already tore the terminal down (left the alt screen, dropped raw
    /// mode) before `catch_unwind` recovered, so the driver must re-enter it
    /// before the next frame. The driver clears the flag once it has restored.
    terminal_lost: Arc<AtomicBool>,
}

#[cfg(test)]
mod e2e;

#[cfg(test)]
mod tests;
