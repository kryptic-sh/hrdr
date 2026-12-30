//! Interactive `ask` modal state, key routing, and queue lifecycle.
//!
//! The `ask` tool blocks on a one-shot reply while the TUI paints the question
//! page. The pending asks mirrored from the session host's ask events live in
//! [`App::pending_asks`] rather than on [`AskModal`] so abort and flush paths
//! can settle every queued request even before its `TurnMsg::Session` wake is
//! processed.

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

/// View state for the currently displayed `ask` question page.
///
/// Carries no reply sender: the live pending ask stays at the front of
/// [`App::pending_asks`], and settling the modal pops and answers it from there.
pub(crate) struct AskModal {
    pub(crate) ask_id: hrdr_agent::AskId,
    pub(crate) request_id: String,
    pub(crate) question: String,
    pub(crate) options: Vec<String>,
    /// Selected row index in `0..=options.len()`, where `options.len()` is
    /// [`CHAT_ABOUT_THIS`].
    pub(crate) selected: usize,
}

impl AskModal {
    pub(crate) fn new(ask_id: hrdr_agent::AskId, question: String, options: Vec<String>) -> Self {
        Self {
            ask_id,
            request_id: hrdr_agent::messaging::identity::generate_request_id(),
            question,
            options,
            selected: 0,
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

impl App {
    /// Whether an `ask` question page is currently open and backed by a live
    /// queued request.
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

    /// Install a modal for the front pending ask when a turn is active.
    ///
    /// If a modal is already open and its front request is still alive, keep it
    /// untouched (preserving `selected`) while later requests wait behind it.
    pub(super) fn install_next_ask(&mut self) {
        let active_turn = self.running() || self.turn_handle.is_some();
        let next = {
            let queue = self.pending_asks.lock().unwrap();
            if !active_turn {
                None
            } else if self.ask.is_some() && !queue.is_empty() {
                return;
            } else {
                queue
                    .front()
                    .map(|ask| AskModal::new(ask.id, ask.question.clone(), ask.options.clone()))
            }
        };
        self.ask = next;
        self.ask_hits.clear();
        if self.ask.is_none() {
            self.modal_close = None;
            self.sync_hub_registration();
        } else {
            self.notify_hub_ask_prompt();
        }
    }

    /// Answer the front queued request with `reply`, then open the next queued
    /// request (if any) or close the page.
    pub(super) fn answer_front_ask(&mut self, reply: AskReply) {
        let active_turn = self.running() || self.turn_handle.is_some();
        let (front, next) = {
            let mut queue = self.pending_asks.lock().unwrap();
            let front = queue.pop_front();
            let next = if active_turn {
                queue
                    .front()
                    .map(|ask| AskModal::new(ask.id, ask.question.clone(), ask.options.clone()))
            } else {
                None
            };
            (front, next)
        };
        if let Some(ask) = front {
            self.answer_session_ask(ask.id, reply);
        }
        self.ask = next;
        self.ask_hits.clear();
        if self.ask.is_none() {
            self.modal_close = None;
            self.sync_hub_registration();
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

    /// Cancel the front queued `ask` request (Esc or `[X]`).
    pub(super) fn cancel_front_ask(&mut self) {
        self.answer_front_ask(AskReply::Cancelled);
    }

    /// Apply an authenticated hub `AskReply` to the open `ask` page.
    ///
    /// Validates the open request, forbids specifying both an option and
    /// `chat_about_it`, and bounds `option` to the model's options. An error
    /// leaves the ask page and queue untouched. `option: None,
    /// chat_about_it: false` cancels the pending ask.
    pub(super) fn apply_hub_ask_reply(
        &mut self,
        request_id: &str,
        option: Option<usize>,
        chat_about_it: bool,
    ) -> Result<(), String> {
        if !self.ask_open() {
            return Err("no ask prompt is open".to_string());
        }
        let ask = self.ask.as_ref().ok_or("no ask prompt is open")?;
        if ask.request_id != request_id {
            return Err(format!(
                "ask request_id mismatch: expected {}",
                ask.request_id
            ));
        }
        if option.is_some() && chat_about_it {
            return Err("ask reply cannot specify both option and chat_about_it".to_string());
        }
        if let Some(idx) = option {
            if idx >= ask.options.len() {
                return Err(format!(
                    "ask option index {idx} out of range ({} options)",
                    ask.options.len()
                ));
            }
            self.pick_ask_row(idx);
            Ok(())
        } else if chat_about_it {
            self.answer_front_ask(AskReply::ChatAboutIt);
            Ok(())
        } else {
            self.cancel_front_ask();
            Ok(())
        }
    }

    /// Cancel every remaining queued ask locally and close the modal, without
    /// answering the host (its cancel or detach settles those asks itself).
    pub(super) fn clear_pending_asks_local(&mut self) {
        {
            let mut queue = self.pending_asks.lock().unwrap();
            queue.clear();
        }
        if self.ask.take().is_some() {
            self.modal_close = None;
        }
        self.ask_hits.clear();
    }

    /// Answer every remaining queued ask as cancelled, then close the modal.
    pub(super) fn drain_asks_cancelled(&mut self) {
        self.answer_pending_asks_cancelled();
    }

    /// Answer every remaining queued ask as cancelled, then close the modal.
    /// Used while a flush waits out calls a cancel could not settle.
    pub(super) fn answer_pending_asks_cancelled(&mut self) {
        let drained: Vec<_> = {
            let mut queue = self.pending_asks.lock().unwrap();
            queue.drain(..).collect()
        };
        for ask in drained {
            self.answer_session_ask(ask.id, AskReply::Cancelled);
        }
        if self.ask.take().is_some() {
            self.modal_close = None;
        }
        self.ask_hits.clear();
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
