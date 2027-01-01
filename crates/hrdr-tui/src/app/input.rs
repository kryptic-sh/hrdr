//! The composer's input: routing a submitted line (slash command, `!`, quit,
//! prompt), paste, the empty check, history recall and taking a queued message back.

use super::*;
use hrdr_app::{
    is_known_command,
    is_quit_command,
};

/// The most characters a single paste may insert — editor buffer or login key
/// field. A poisoned clipboard (a web page can set it) must not grow the buffer
/// into a multi-MB re-wrap-per-frame cost, and a pasted API key is small by
/// construction, so the cap never binds a real paste.
pub(super) const MAX_PASTE_CHARS: usize = 256 * 1024;

impl App {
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
    /// A draft submits as the items it is written from
    /// ([`hrdr_agent::split_draft`]): each line starting with `/`, `!` or `:!` is
    /// one item, each run of other lines one message, in order. `from_hub`
    /// leaves the local composer, history and pending attachments untouched and
    /// returns an error for input that was not accepted.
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
        let items = hrdr_agent::split_draft(&input);
        let mut action = Action::None;
        for (index, item) in items.iter().enumerate() {
            match self.route_input_item(item.clone(), hold_while_picker, from_hub) {
                Ok(next) => {
                    if matches!(action, Action::None) {
                        action = next;
                    }
                }
                // One item failing stops the draft: what was submitted before it
                // stays submitted, and every item after it goes back where the
                // user can still send it instead of vanishing.
                Err(message) => {
                    return Err(self.keep_unsent_items(&items[index + 1..], message, from_hub));
                }
            }
        }
        Ok(action)
    }

    /// An item of a draft failed: hand back `unsent`, the items written after
    /// it, along with the error. Locally they go into the composer, where the
    /// user can edit and resend them; from the hub there is no composer, so the
    /// error names them and the reply carries them back.
    fn keep_unsent_items(
        &mut self,
        unsent: &[hrdr_agent::DraftItem],
        message: String,
        from_hub: bool,
    ) -> String {
        let rest = unsent
            .iter()
            .map(hrdr_agent::DraftItem::text)
            .collect::<Vec<_>>()
            .join("\n");
        if rest.is_empty() {
            return message;
        }
        if from_hub {
            return format!("{message} — the lines after it were not run:\n{rest}");
        }
        // Whatever the failing item left in the composer (a message the queue
        // refused is put back there) stays above the unsent lines.
        let typed = self.editor.content();
        let kept = if typed.trim().is_empty() {
            rest
        } else {
            format!("{typed}\n{rest}")
        };
        self.editor.replace_content(&kept);
        message
    }

    /// Route one item of a submitted draft: a message for the model, a slash
    /// command, or a shell escape.
    fn route_input_item(
        &mut self,
        item: hrdr_agent::DraftItem,
        hold_while_picker: bool,
        from_hub: bool,
    ) -> Result<Action, String> {
        match item {
            hrdr_agent::DraftItem::Shell(line) => self.route_shell_escape(&line, from_hub),
            hrdr_agent::DraftItem::Slash(line) => {
                self.route_slash_command(&line, hold_while_picker, from_hub)
            }
            hrdr_agent::DraftItem::Message(text) => {
                self.route_message(&text, hold_while_picker, from_hub)
            }
        }
    }

    /// A `!command` / `:!command` item: the user-initiated shell escape. It runs
    /// detached as a background command (no sandbox, no guardrails, no
    /// transcript tool block), and its output reaches the model as a normal
    /// background delivery. `:!` is the same escape under the ex-style prefix —
    /// vim muscle memory means the shell, never a command named `!`.
    ///
    /// While the session's agent is busy it is queued in order behind what was
    /// submitted before it instead of running detached at once, and runs when
    /// the queue reaches it ([`Self::run_queued_shell`]).
    fn route_shell_escape(&mut self, line: &str, from_hub: bool) -> Result<Action, String> {
        if from_hub && self.session_jailed() {
            return Err(
                "`!command` and `:!command` are not available from the remote hub in a \
                 jailed session: the user shell runs outside the jail"
                    .to_string(),
            );
        }
        let cmd = line
            .strip_prefix(":!")
            .or_else(|| line.strip_prefix('!'))
            .unwrap_or(line)
            .trim()
            .to_string();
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
        if self.input_queue_busy() {
            return Ok(self.queue_shell_escape(cmd));
        }
        match self.user_shell_command(cmd) {
            Ok(()) => Ok(Action::None),
            Err(msg) => {
                if !from_hub {
                    self.system(msg.clone());
                }
                Err(msg)
            }
        }
    }

    /// Queue a `!command` behind the session's busy agent
    /// ([`hrdr_agent::QueuedCommand::Shell`]), in order with the messages and
    /// commands around it, and say so.
    fn queue_shell_escape(&mut self, command: String) -> Action {
        let notice = match self
            .registry
            .input_queue(hrdr_agent::MAIN_KEY)
            .queue_command(hrdr_agent::QueuedCommand::Shell {
                agent: hrdr_agent::AgentRef::Main,
                command,
            }) {
            Ok(()) => "shell command queued — runs after the current turn ends".to_string(),
            Err(_) => "there is no agent to send to — that !command was not queued".to_string(),
        };
        self.system(notice);
        Action::None
    }

    /// A `/name …` item: a slash command, handled locally and never sent to the
    /// model.
    fn route_slash_command(
        &mut self,
        line: &str,
        hold_while_picker: bool,
        from_hub: bool,
    ) -> Result<Action, String> {
        let slash_handled = if from_hub {
            self.handle_hub_slash(line)?
        } else {
            // Empty the box before the command runs, not after: a command
            // fills it (`/paste`), and a clear that followed the command
            // wiped whatever it put there. Not a command after all → the
            // paths below clear the box, hold it, or send it and put it
            // back when the queue refuses it.
            self.editor.set_content("");
            self.handle_slash(line)
        };
        if slash_handled {
            if !from_hub {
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
        if let Some(first) = line.split_whitespace().next()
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
        // A line that only looked like a command is message text after all.
        self.route_message(line, hold_while_picker, from_hub)
    }

    /// A message item: the model's turn, on whichever agent the input box is
    /// looking at.
    fn route_message(
        &mut self,
        text: &str,
        hold_while_picker: bool,
        from_hub: bool,
    ) -> Result<Action, String> {
        // A launch line that would become a model turn waits for the pick: the
        // picker that is open exists to replace the identity the account just
        // refused. Everything else already ran, so `/commands`, `!cmd` and
        // `:!cmd` keep doing their work immediately — as do quit words.
        if hold_while_picker && self.model_selector.is_some() {
            // A draft can hold more than one message item. Every one of them
            // waits for the pick, in order: none replaces the one before it.
            self.held_startup_input = Some(match self.held_startup_input.take() {
                Some(held) => format!("{held}\n{text}"),
                None => text.to_string(),
            });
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
            self.send_to_subagent(self.panes.active().key(), text.to_string());
            self.run_deferred_startup_work();
            return Ok(Action::None);
        }
        self.send_main_ex(text, !from_hub)?;
        Ok(Action::None)
    }

    /// Whether an item submitted now has to wait its turn behind the session's
    /// agent: a turn or a compaction is in flight (or this frontend still holds
    /// one's handle), or a command is already queued ahead of it.
    pub(super) fn input_queue_busy(&self) -> bool {
        self.running() || self.turn_handle.is_some() || self.queued_commands() > 0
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

    /// Route pasted text: the `/login` key field takes it whole (an API key
    /// paste must not leak into the editor/history); a paste while any other
    /// full-page modal owns the page goes nowhere; otherwise it goes to the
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
        // A modal that owns the page captures every input: only the login key
        // field takes a paste, and the rest swallow it rather than typing into
        // the composer hidden under the page.
        if self.modal_owns_page() && !matches!(self.login_modal, Some(LoginModal::Key { .. })) {
            return;
        }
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
    pub(super) fn paste_clipboard(&mut self) {
        let cwd = self.tools_cwd();
        let stem = format!("pasted-{}", self.paste_seq + 1);
        let policy = self.agent.sandbox_policy();
        match hrdr_app::clipboard_paste(
            &self.clipboard,
            &cwd,
            &stem,
            self.unix_style_paths(),
            &policy,
        ) {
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
    /// `trim()` rather than `is_empty()`: spaces and newlines alone are no message,
    /// and are not sent either.
    pub(crate) fn composer_is_empty(&self) -> bool {
        self.editor.content().trim().is_empty() && self.pending_attachments.is_empty()
    }

    /// Record a submitted input for Up/Down recall (shared browser).
    pub(super) fn record_history(&mut self, input: &str) {
        self.history.record(input);
    }

    /// Recall the previous (older) submission into the input.
    pub(super) fn history_prev(&mut self) {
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
    pub(super) fn take_queued_into_input(&mut self) -> bool {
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
    pub(super) fn history_next(&mut self) {
        self.suppress_completions = true;
        let current = self.editor.content();
        if let Some(text) = self.history.recall_next(&current) {
            self.editor.replace_content(&text);
        }
    }
}
