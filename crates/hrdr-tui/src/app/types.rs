//! The values `App` holds or hands to its driver: the notice popup, `/login`
//! modal, key `Action`, mouse rects and selection, hub disconnect state,
//! stashed draft, and what a `!command` or a cancel reports.

use super::*;

/// One live panel's scroll state: where its window stands, and whether the
/// reader put it there.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PanelScroll {
    /// The body row the window started at in the last frame drawn — where a
    /// first notch starts from while the panel is still following its active
    /// row.
    pub(crate) start: usize,
    /// The row the reader scrolled the window to. `None` while the panel
    /// follows its active row (the agent on screen, the in-progress todo, the
    /// newest background command).
    pub(crate) offset: Option<usize>,
}

impl PanelScroll {
    /// Move the window one row for a wheel notch — `up` shows earlier rows. The
    /// frame that draws the panel clamps it inside the list and writes the
    /// clamped row back, so the notch needs no bounds of its own and a burst of
    /// notches before the next draw still lands at the end of the list.
    ///
    /// One row, where the transcript's wheel moves `MOUSE_SCROLL_LINES` rows a
    /// notch: a panel shows a handful of rows, and a notch that moved the whole
    /// page would skip the rows the reader is stepping through.
    pub(crate) fn wheel(&mut self, up: bool) {
        let from = self.offset.unwrap_or(self.start);
        self.offset = Some(if up { from.saturating_sub(1) } else { from + 1 });
    }
}

/// An opened session waiting for the jailed-resume confirmation.
pub(crate) enum PendingJailedResume {
    /// Startup auto-resume, already loaded (and tail-first if applicable) under
    /// its open-lock.
    Auto {
        id: String,
        session: hrdr_app::Session,
        lock: hrdr_app::SessionLock,
        backfill: Option<hrdr_app::BackfillSpec>,
    },
    /// An explicit `/resume`, picker or hub resume, open-locked.
    Locked {
        id: String,
        session: hrdr_app::Session,
        lock: hrdr_app::SessionLock,
    },
    /// A busy-resume fork of a jailed source.
    Fork {
        source_id: String,
        path: std::path::PathBuf,
    },
}

/// A running user `!command`: the background-registry entry it registered, and
/// the command itself for the history note a cancel writes.
pub(crate) struct UserShell {
    /// Registry id of the detached run — the panel row, the wake notice, and
    /// what a cancel marks cancelled.
    pub(super) bg_id: u64,
    /// The command as typed, for the model's history note on cancel.
    pub(super) command: String,
}

/// What a model-turn cancellation did, for callers that report or discard the
/// queued messages instead of restoring them into the composer.
pub(crate) struct CancelOutcome {
    /// Special deliveries (peers, tool reports, harness notes, orchestrator
    /// instructions) left queued for the next turn.
    pub(crate) kept_specials: usize,
    /// User-authored messages taken off the queue.
    pub(crate) discarded: usize,
    /// Queued commands (`/compact`) dropped with the queue.
    pub(crate) dropped_commands: usize,
    /// Whether a blocking ask (guardrail approval, provider permission) was
    /// settled by the cancel; a queued question stays open.
    pub(crate) settled_asks: bool,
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
    /// Interactive `/background` command list (opened by `/background`, `F3` or
    /// the status bar count). Refreshes live on render and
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
    /// The full diff of a middle-truncated `edit`/`replace` block, opened by
    /// clicking the truncated block in the transcript. Static text: a finished
    /// call's result does not change.
    Diff,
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
    /// For [`PopupKind::Usage`], the row width the page text was rendered at;
    /// a terminal resize re-renders it at the new width instead of re-wrapping
    /// bars drawn for the old one. Zero for other popups.
    pub(crate) cols: u32,
}

impl NoticePopup {
    pub(crate) fn new(text: String) -> Self {
        Self {
            text,
            scroll: 0,
            max_scroll: 0,
            page: 0,
            kind: PopupKind::Notice,
            cols: 0,
        }
    }

    pub(crate) fn usage(text: String, cols: u32) -> Self {
        Self {
            text,
            scroll: 0,
            max_scroll: 0,
            page: 0,
            kind: PopupKind::Usage,
            cols,
        }
    }

    pub(crate) fn background_list(text: String, items: Vec<(u64, Option<String>)>) -> Self {
        Self {
            text,
            scroll: 0,
            max_scroll: 0,
            page: 0,
            kind: PopupKind::BackgroundList { selected: 0, items },
            cols: 0,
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
            cols: 0,
        }
    }

    /// A truncated `edit`/`replace` diff's full text: its heading line on the
    /// title row and the whole diff beneath it, colored as the transcript
    /// colors it.
    pub(crate) fn diff(text: String) -> Self {
        Self {
            text,
            scroll: 0,
            max_scroll: 0,
            page: 0,
            kind: PopupKind::Diff,
            cols: 0,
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
    /// A page of "Continue with ChatGPT".
    ChatGpt(ChatGptPage),
}

/// The pages of "Continue with ChatGPT".
pub(crate) enum ChatGptPage {
    /// The saved accounts, and a row after them to add another.
    Accounts {
        accounts: Vec<hrdr_agent::chatgpt_sign_in::AccountSummary>,
        selected: usize,
        /// An API key comes before any of their plans.
        api_key_in_use: bool,
    },
    /// Waiting for the browser. Esc cancels.
    Browser {
        login_id: u64,
        /// What to show; `None` until the sign-in has one.
        page: Option<BrowserPage>,
    },
    /// A sign-in being taken up, a switch or a sign-out. Closing the page does
    /// not stop it.
    Working { login_id: u64, what: String },
    /// Signed in, but the saved API key still comes first: keep it (row 0, the
    /// default) or remove it for the plan (row 1).
    SavedKey {
        account: hrdr_agent::chatgpt_sign_in::AccountSummary,
        /// The model to keep if the plan lists it.
        current: Option<String>,
        selected: usize,
        /// What will take over from the plan at the next launch.
        warning: Option<&'static str>,
    },
    /// The one-time notice of the first sign-in with plan use.
    Welcome,
}

/// The sign-in page a browser was asked to open.
pub(crate) struct BrowserPage {
    /// The URL without the account hints, safe to show.
    pub(crate) url: String,
    /// Why no browser could be started.
    pub(crate) error: Option<String>,
}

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
    pub(super) anchor: (u16, u16),
    pub(super) head: (u16, u16),
    /// The pane the drag started in: its rect decides where the head clamps and
    /// which horizontal band [`paint_selection`](crate::ui::paint_selection)
    /// reads interior rows over.
    pub(super) area: SelectionArea,
    /// The button is still down: the head still follows the pointer.
    pub(super) dragging: bool,
    /// The pointer left the anchor cell, which is what tells a selection from a
    /// plain click (the click the transcript's blocks answer to).
    pub(super) moved: bool,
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

/// Whether a hub-originated disconnect has been requested and whether its
/// acknowledgement flush has already been scheduled for that connection.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum HubDisconnectState {
    Requested(u64),
    Flushing(u64),
}

/// One draft put aside with Ctrl+S: the message being written, whole.
///
/// The text alone was not the draft — a pasted image sits beside it on the
/// composer and is just as much part of the message — so stashing only the text
/// left the image behind for whatever draft was popped next, reuniting words and
/// a picture that were never typed together.
pub(crate) struct StashedDraft {
    pub(super) text: String,
    pub(super) attachments: Vec<hrdr_tools::Attachment>,
}
