//! Interactive `ask` page state, key routing, and queue lifecycle.
//!
//! The page shows the front of the ask queue: a queued question (`AskKind::Question`,
//! which the `ask` tool returns from at once) and a blocking ask (a guardrail
//! approval or a provider permission, whose tool call is waiting for the
//! answer). Answering is the same `SessionCommand::Answer` either way; the host
//! delivers a queued question's answer to the asking agent as a message, so the
//! page is answerable at any time, with or without a turn in flight. The
//! pending asks mirrored from the session host's ask events live in
//! [`App::pending_asks`] rather than on [`AskModal`] so abort and flush paths
//! can settle every queued request even before its `TurnMsg::Session` wake is
//! processed.

use std::collections::VecDeque;

use crossterm::event::{
    KeyCode,
    KeyEvent,
    KeyModifiers,
};
use hrdr_tools::AskReply;

use super::{
    Action,
    App,
};

/// Fixed final option appended by the TUI to every `ask` modal.
///
/// The model never supplies this row and it does not count toward
/// `max_ask_options`. Picking it sends [`AskReply::ChatAboutIt`].
pub(crate) const CHAT_ABOUT_THIS: &str = "Chat about this";

/// The hub's request id for a pending ask: `<ask-#N>` is the host's own id, so
/// an open ask keeps one name from the turn that asked it to the answer a hub
/// `AskReply` carries, and every open ask in the queue has one.
pub(super) fn hub_ask_request_id(id: hrdr_agent::AskId) -> String {
    format!("ask-{id}")
}

/// View state for the currently displayed `ask` page.
///
/// Carries no reply sender: the ask stays in [`App::pending_asks`], and
/// settling the modal answers it from there.
pub(crate) struct AskModal {
    pub(crate) ask_id: hrdr_agent::AskId,
    pub(crate) request_id: String,
    pub(crate) question: String,
    pub(crate) options: Vec<String>,
    /// Selected row index in `0..=options.len()`, where `options.len()` is
    /// [`CHAT_ABOUT_THIS`].
    pub(crate) selected: usize,
    /// Whether the tool call that asked is waiting for this answer (a guardrail
    /// approval or a provider permission) rather than a queued question.
    pub(crate) blocking: bool,
}

impl AskModal {
    pub(crate) fn new(ask: &hrdr_agent::PendingAsk) -> Self {
        Self {
            ask_id: ask.id,
            request_id: hub_ask_request_id(ask.id),
            question: ask.question.clone(),
            options: ask.options.clone(),
            selected: 0,
            blocking: ask.kind.is_blocking(),
        }
    }

    /// Total number of selectable rows: model options plus [`CHAT_ABOUT_THIS`].
    pub(crate) fn row_count(&self) -> usize {
        self.options.len() + 1
    }

    pub(crate) fn up(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    pub(crate) fn down(&mut self) {
        if self.selected + 1 < self.row_count() {
            self.selected += 1;
        }
    }

    /// Convert a 0-based row index into its [`AskReply`], or `None` if out of
    /// range.
    pub(crate) fn reply_for(&self, index: usize) -> Option<AskReply> {
        if let Some(text) = self.options.get(index) {
            Some(AskReply::Chosen {
                option: index + 1,
                text: text.clone(),
            })
        } else if index == self.options.len() {
            Some(AskReply::ChatAboutIt)
        } else {
            None
        }
    }
}

/// The page for the front of `queue`, when it may take over the screen: a
/// queued question is answerable at any time, while a blocking ask belongs to
/// the tool call waiting on it and only opens while a turn is in flight.
fn front_modal(queue: &VecDeque<hrdr_agent::PendingAsk>, active_turn: bool) -> Option<AskModal> {
    let front = queue.front()?;
    if front.kind.is_blocking() && !active_turn {
        return None;
    }
    Some(AskModal::new(front))
}

impl App {
    /// Whether the open `ask` page is backed by an ask still in the queue.
    ///
    /// Both halves must hold: a stale `Some(AskModal)` with an empty queue
    /// never owns keys, clicks, or the draw dispatch.
    pub(crate) fn ask_open(&self) -> bool {
        self.ask.as_ref().is_some_and(|ask| {
            self.pending_asks
                .lock()
                .unwrap()
                .iter()
                .any(|entry| entry.id == ask.ask_id)
        })
    }

    /// Install a modal for the front pending ask.
    ///
    /// The open queue is shown whenever a queued question is waiting — with no
    /// turn in flight too — so the user can work through it at any time. If a
    /// modal is already open and its front request is still alive, keep it
    /// untouched (preserving `selected`) while later requests wait behind it.
    pub(super) fn install_next_ask(&mut self) {
        let active_turn = self.running() || self.turn_handle.is_some();
        let kept = {
            let queue = self.pending_asks.lock().unwrap();
            if self.ask.is_some() && !queue.is_empty() {
                true
            } else {
                self.ask = front_modal(&queue, active_turn);
                false
            }
        };
        if kept {
            // A question that joined behind the page's own: the page keeps its
            // front, so only the open queue the hub draws changed.
            self.sync_hub_asks();
            return;
        }
        self.ask_hits.clear();
        if self.ask.is_none() {
            self.modal_close = None;
            self.sync_hub_registration();
            self.sync_hub_asks();
        } else {
            self.notify_hub_ask_prompt();
        }
    }

    /// Put the questions a resumed session left open back in the queue, on the
    /// page and in the host, so answering one still reaches the agent that
    /// asked. The host announces each on its event log like a fresh ask; the
    /// pump then finds it already in [`Self::pending_asks`] and leaves it.
    ///
    /// The saved list stays on the adopted state: the mirror holds it from here
    /// on, so the next sync writes the same list — or less, once a question is
    /// answered — and a save that lands before that sync, as `rebirth`'s
    /// clearing of its continuation marker does straight through `self.state()`,
    /// still finds the open questions there.
    pub(super) fn restore_pending_asks(&mut self) {
        let Some(handle) = self
            .main_session
            .as_ref()
            .map(|session| session.handle.clone())
        else {
            // No host to answer through: the state keeps the list for a resume
            // in a process that has one.
            return;
        };
        let saved = self.state().pending_asks.clone();
        let asks: Vec<hrdr_agent::PendingAsk> =
            saved.iter().map(hrdr_agent::PendingAsk::from).collect();
        if asks.is_empty() {
            return;
        }
        {
            let mut queue = self
                .pending_asks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for ask in &asks {
                if !queue.iter().any(|entry| entry.id == ask.id) {
                    queue.push_back(ask.clone());
                }
            }
        }
        handle.restore_asks(asks);
        self.install_next_ask();
    }

    /// Answer the front queued request with `reply`, then open the next queued
    /// request (if any) or close the page.
    pub(super) fn answer_front_ask(&mut self, reply: AskReply) {
        let front = self.pending_asks.lock().unwrap().front().map(|ask| ask.id);
        match front {
            Some(ask_id) => self.answer_queued_ask(ask_id, reply),
            None => {
                // Nothing left in the queue: a stale page has nothing to show.
                self.ask = None;
                self.ask_hits.clear();
                self.modal_close = None;
                self.sync_hub_registration();
                self.sync_hub_asks();
            }
        }
    }

    /// Answer the open ask `ask_id` with `reply` wherever it sits in the queue,
    /// and move the page on to the next open ask — or close it — when that was
    /// the one the page showed.
    ///
    /// A question behind the page's own is answerable too: the hub draws the
    /// whole queue and addresses an entry by its own request id, so the page
    /// keeps its front while the queue it draws drains underneath.
    pub(super) fn answer_queued_ask(&mut self, ask_id: hrdr_agent::AskId, reply: AskReply) {
        let active_turn = self.running() || self.turn_handle.is_some();
        let was_page = self.ask.as_ref().is_some_and(|ask| ask.ask_id == ask_id);
        let (answered, next) = {
            let mut queue = self.pending_asks.lock().unwrap();
            let answered = queue
                .iter()
                .position(|entry| entry.id == ask_id)
                .and_then(|at| queue.remove(at));
            (answered, front_modal(&queue, active_turn))
        };
        if let Some(ask) = answered {
            self.answer_session_ask(ask.id, reply);
        }
        if !was_page {
            self.sync_hub_asks();
            return;
        }
        self.ask = next;
        self.ask_hits.clear();
        if self.ask.is_none() {
            self.modal_close = None;
            self.sync_hub_registration();
            self.sync_hub_asks();
        } else {
            self.notify_hub_ask_prompt();
        }
    }

    /// Pick the 0-based row `row` on the open `ask` modal.
    pub(super) fn pick_ask_row(&mut self, row: usize) {
        if let Some(reply) = self.ask.as_ref().and_then(|ask| ask.reply_for(row)) {
            self.answer_front_ask(reply);
        }
    }

    /// Dismiss the front queued ask (Esc or `[X]`): the confirming tool is told
    /// the user cancelled, and a queued question is reported as dismissed
    /// without an answer.
    pub(super) fn cancel_front_ask(&mut self) {
        self.answer_front_ask(AskReply::Cancelled);
    }

    /// Apply an authenticated hub `AskReply` to the open queue.
    ///
    /// The request id names one open ask — the page's front or any question
    /// waiting behind it — and an id no open ask wears is refused without
    /// touching the queue. Specifying both an option and `chat_about_it` is
    /// refused, `option` is bounded to that ask's options, and `option: None,
    /// chat_about_it: false` cancels the ask.
    pub(super) fn apply_hub_ask_reply(
        &mut self,
        request_id: &str,
        option: Option<usize>,
        chat_about_it: bool,
    ) -> Result<(), String> {
        if option.is_some() && chat_about_it {
            return Err("ask reply cannot specify both option and chat_about_it".to_string());
        }
        let target = self
            .pending_asks
            .lock()
            .unwrap()
            .iter()
            .find(|ask| hub_ask_request_id(ask.id) == request_id)
            .cloned()
            .ok_or_else(|| format!("no open ask has request_id {request_id}"))?;
        let reply = match option {
            Some(index) => {
                let Some(text) = target.options.get(index) else {
                    return Err(format!(
                        "ask option index {index} out of range ({} options)",
                        target.options.len()
                    ));
                };
                AskReply::Chosen {
                    option: index + 1,
                    text: text.clone(),
                }
            }
            None if chat_about_it => AskReply::ChatAboutIt,
            None => AskReply::Cancelled,
        };
        self.answer_queued_ask(target.id, reply);
        Ok(())
    }

    /// Drop every blocking ask from the local queue and close its page, without
    /// answering the host (its cancel or detach settles those itself). A queued
    /// question is kept: the host leaves it open, so it stays in the queue for
    /// the user to answer. Returns whether a blocking ask was dropped.
    pub(super) fn clear_pending_asks_local(&mut self) -> bool {
        let dropped = {
            let mut queue = self.pending_asks.lock().unwrap();
            let before = queue.len();
            queue.retain(|ask| !ask.kind.is_blocking());
            queue.len() != before
        };
        let modal_gone = self.ask.as_ref().is_some_and(|ask| {
            !self
                .pending_asks
                .lock()
                .unwrap()
                .iter()
                .any(|entry| entry.id == ask.ask_id)
        });
        if !dropped && !modal_gone {
            return false;
        }
        if modal_gone {
            self.ask = None;
            self.modal_close = None;
            self.ask_hits.clear();
        }
        self.install_next_ask();
        dropped
    }

    /// Settle every blocking ask as cancelled, then close its page.
    pub(super) fn drain_asks_cancelled(&mut self) -> bool {
        self.answer_pending_asks_cancelled()
    }

    /// Answer every remaining blocking ask as cancelled, then close its page.
    /// Used while a flush waits out calls a cancel could not settle. A queued
    /// question is left open: its tool call has already returned, so its answer
    /// still reaches the agent when the user gives it.
    ///
    /// Returns whether a blocking ask was settled; with nothing blocking to
    /// settle this is a no-op, so the end of an ordinary turn leaves the page
    /// and the hub registration alone.
    pub(super) fn answer_pending_asks_cancelled(&mut self) -> bool {
        let settled: Vec<_> = {
            let mut queue = self.pending_asks.lock().unwrap();
            let (settled, kept): (Vec<_>, Vec<_>) =
                queue.drain(..).partition(|ask| ask.kind.is_blocking());
            queue.extend(kept);
            settled
        };
        if settled.is_empty() {
            return false;
        }
        for ask in settled {
            self.answer_session_ask(ask.id, AskReply::Cancelled);
        }
        let modal_gone = self.ask.as_ref().is_some_and(|ask| {
            !self
                .pending_asks
                .lock()
                .unwrap()
                .iter()
                .any(|entry| entry.id == ask.ask_id)
        });
        if modal_gone {
            self.ask = None;
            self.modal_close = None;
            self.ask_hits.clear();
        }
        self.install_next_ask();
        true
    }

    /// Handle a key event while [`Self::ask_open`] is true.
    ///
    /// Owns every key: nothing falls through to covered selectors, the notice
    /// popup, completion acceptance, `Ctrl+Enter` flush, or session chords.
    pub(super) fn ask_key(&mut self, key: KeyEvent) -> Action {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('c') => {
                    // End the turn directly, skipping the composer-clear step
                    // Ctrl+C takes outside the ask page so a draft stays intact.
                    self.cancel_in_flight();
                    self.quit_armed = false;
                }
                KeyCode::Char('q') => {
                    self.request_quit();
                }
                // Swallow every other Ctrl chord (Ctrl+Enter, Ctrl+S, …).
                _ => {}
            }
            return Action::None;
        }

        if key.modifiers.contains(KeyModifiers::ALT) {
            return Action::None;
        }

        match key.code {
            KeyCode::Esc => {
                self.cancel_front_ask();
            }
            KeyCode::Up if key.modifiers.is_empty() => {
                if let Some(ask) = &mut self.ask {
                    ask.up();
                }
            }
            KeyCode::Down if key.modifiers.is_empty() => {
                if let Some(ask) = &mut self.ask {
                    ask.down();
                }
            }
            KeyCode::Enter => {
                if key.modifiers.is_empty() && self.composer_is_empty() {
                    if let Some(selected) = self.ask.as_ref().map(|ask| ask.selected) {
                        self.pick_ask_row(selected);
                    }
                } else {
                    self.feed_ask_editor_key(key);
                }
            }
            KeyCode::Char(c @ '1'..='9') if key.modifiers.is_empty() => {
                if self.composer_is_empty() {
                    let idx = (c as usize) - ('1' as usize);
                    if self.ask.as_ref().is_some_and(|ask| idx < ask.row_count()) {
                        self.pick_ask_row(idx);
                    }
                } else {
                    self.feed_ask_editor_key(key);
                }
            }
            KeyCode::Char(_)
            | KeyCode::Backspace
            | KeyCode::Delete
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Home
            | KeyCode::End => {
                self.feed_ask_editor_key(key);
            }
            _ => {}
        }

        Action::None
    }

    /// Feed a key to the composer without consulting `wants_submit`, so typing
    /// or pressing Enter while an `ask` modal is open never submits a message.
    fn feed_ask_editor_key(&mut self, key: KeyEvent) {
        if let Some(ekey) = hrdr_editor::key_from_crossterm(&key) {
            self.suppress_completions = false;
            self.editor.feed_key(ekey);
            if let Some(why) = self.editor.take_notice() {
                self.toasts.warn(why);
            }
        }
    }
}
