//! Key routing: `on_key`, and disarming the double-press confirmations.

use super::*;
use crossterm::event::KeyEventKind;

impl App {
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

        // A jailed-session resume confirmation owns every key while armed.
        if self.jailed_resume_key(key) {
            return Action::None;
        }

        // A `/resume` refused a session held open elsewhere and armed an offer to
        // open a forked copy: `f`/`y` forks, any other key cancels (and is then
        // handled normally — we don't swallow unrelated input). Only Esc and Ctrl+C end
        // here: they answer the offer, and must not go on to stop a failed turn that
        // waits. Mirrors the `quit_armed` armed-flag pattern.
        if self.pending_fork.is_some() {
            let confirm = key.modifiers.is_empty()
                && matches!(key.code, KeyCode::Char('f') | KeyCode::Char('y'));
            if confirm {
                let (id, path) = self.pending_fork.take().expect("just checked is_some");
                self.fork_session(id, &path);
                return Action::None;
            }
            self.pending_fork = None;
            if key.code == KeyCode::Esc || is_ctrl_c {
                self.cancel_armed = false;
                self.quit_armed = false;
                return Action::None;
            }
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

        // A listed activity section's keyboard cursor takes its own keys: the
        // arrows (or `j`/`k` with the editor idle in Normal mode) walk the rows,
        // Enter/Space toggles the row, Esc folds the list. Any other key drops
        // the cursor and falls through to the editor and the handlers below.
        if let Some(action) = self.activity_list_key(key) {
            return action;
        }

        // Ctrl+C / Ctrl+Q / Ctrl+G, plus vim-mode scroll.
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                // Ctrl+C, most-local-first: put a non-empty input box aside on
                // the draft stack, else interrupt what is in flight or let go of
                // a failed turn that waits, else arm quit — and a second
                // consecutive Ctrl+C on that armed, idle, empty state quits.
                KeyCode::Char('c') => {
                    // A pasted image is part of the half-written message, so a
                    // box holding one is not empty: Ctrl+C puts it aside with
                    // the text, on the stack `Ctrl+S` hands drafts back from —
                    // the indicator says how many wait there.
                    if !self.composer_is_empty() {
                        self.stash_draft();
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
                // anything in it goes onto the stash, an empty one pops the
                // newest draft back. A stack, so several drafts can wait at once
                // (last stashed is first back).
                //
                // A box holding only a pasted image counts as a draft here for
                // the same reason it does for Ctrl+C ([`Self::composer_is_empty`]).
                // Popping onto it would have to either merge the image into an
                // unrelated draft or discard it.
                KeyCode::Char('s') => {
                    if self.composer_is_empty() {
                        if let Some(stashed) = self.stash.pop() {
                            self.editor.replace_content(&stashed.text);
                            self.pending_attachments = stashed.attachments;
                        }
                    } else {
                        self.stash_draft();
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

        // Esc interrupts what is in flight — a turn or a user `!command` — or lets go
        // of a failed turn that waits, but only on a second consecutive press, so a
        // stray Esc can't kill a long turn. Only while the editor is idle: in vim, Esc
        // first leaves Insert or Visual, or drops a half-typed chord or search (plain:
        // always idle, since Esc is otherwise unused).
        if key.code == KeyCode::Esc
            && key.modifiers.is_empty()
            && self.editor.is_idle()
            && self.interruptible()
        {
            if std::mem::take(&mut self.cancel_armed) {
                self.cancel_in_flight();
            } else {
                self.cancel_armed = true;
            }
            return Action::None;
        }

        // Jump between the user messages (any mode, like PageUp/PageDown below):
        // Shift+Up goes to the newest user message that starts above the
        // viewport's first row — at the bottom, the newest prompt, or the newest
        // one hidden above the viewport when the last prompt still sits on
        // screen — so each press lands strictly earlier until the first message,
        // and Shift+Down to the next one after it, or back to following the
        // newest output when none lies below. Both ride `pending_goto`, the jump
        // a click on the excerpt band takes.
        if key.modifiers == KeyModifiers::SHIFT {
            match key.code {
                KeyCode::Up => {
                    if let Some(mark) =
                        crate::ui::previous_user_message(&self.user_marks, self.viewport_top())
                    {
                        self.pending_goto = Some(mark.number);
                    }
                    return Action::None;
                }
                KeyCode::Down => {
                    // Following the newest output, nothing lies below the view.
                    if self.scroll_offset > 0 {
                        match crate::ui::next_user_message(&self.user_marks, self.viewport_top()) {
                            Some(mark) => self.pending_goto = Some(mark.number),
                            None => self.scroll_offset = 0,
                        }
                    }
                    return Action::None;
                }
                _ => {}
            }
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

    /// Drop both double-press arms (quit, interrupt): any input that isn't the
    /// armed key itself breaks the sequence.
    pub(super) fn disarm(&mut self) {
        self.quit_armed = false;
        self.cancel_armed = false;
    }

    /// Put the composer aside on the draft stack: the whole composer travels,
    /// text and attachments together, and the box comes back empty. `Ctrl+S`
    /// pushes with it and pops with an empty box, `Ctrl+C` pushes with it too —
    /// one stack, so an interrupted draft waits where `Ctrl+S` hands it back.
    fn stash_draft(&mut self) {
        self.stash.push(StashedDraft {
            text: self.editor.content(),
            attachments: std::mem::take(&mut self.pending_attachments),
        });
        self.editor.set_content("");
    }

    /// The from-top row the viewport's first visible row sits on, from the last
    /// draw's scroll position (`scroll_offset` counts rows up from the bottom).
    fn viewport_top(&self) -> usize {
        self.max_scroll.saturating_sub(self.scroll_offset)
    }
}
