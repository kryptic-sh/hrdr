//! The message history (read, clear, resume, user notes) and the gateway
//! session id of the conversation.

use super::*;

impl Agent {
    /// Whether a turn that brings no message has something to answer. An ACP agent
    /// is sent only user messages that came after the last reply, and unsent notes:
    /// after a tool round there are none of the first, and with no notes either such
    /// a turn sends nothing and ends as if it had succeeded.
    pub fn answers_without_a_message(&self) -> bool {
        self.resolved.acp().is_none()
            || self
                .messages
                .last()
                .is_some_and(|message| message.role == Role::User)
    }

    pub fn messages(&self) -> &[ChatMessage] {
        &self.messages
    }

    /// Reset the conversation to a fresh state — as if the agent was just
    /// constructed for the current cwd. Drops all history and **re-reads
    /// `AGENTS.md`**, so an updated or removed project-instructions file is
    /// reflected (the old system prompt is not kept around).
    ///
    /// Also aborts any running background sub-agent tasks so stale results from
    /// a previous session don't land in the new conversation, and removes all
    /// background-registry / background live-subagent entries from the previous
    /// session.
    ///
    /// The new conversation starts having announced nothing: its announced
    /// notices are cleared, so a skipped file is announced to it again.
    pub fn clear(&mut self) {
        self.abort_background_tasks();
        // A run spawned while this clear waited for the agent left a pointer.
        self.registry.discard_recorded_runs();
        Arc::make_mut(&mut self.messages).clear();
        self.reset_session_cost();
        self.announced_notices.clear();
        self.refresh_system();
        // A fresh conversation deserves a fresh chance at proactive compaction —
        // whatever made the summarizer fail belonged to the old history (or was
        // transient), not to this agent for the rest of the session.
        self.self_compact_failed_at = None;
        // A new conversation's first compaction cycle gets its own nudge; one
        // nudged for the old history must not silence it.
        self.compaction_memory_nudge = None;
        // A cleared conversation is a NEW conversation: it must not keep the
        // previous one's gateway session id (OpenCode / Command Code), or the
        // gateway would group two unrelated conversations together.
        self.session_id = new_prompt_cache_key();
        self.client.set_session_id(Some(self.session_id.clone()));
        self.ctx.session_id = Some(self.session_id.clone());
        self.set_acp_session(None);
        self.pending_acp_resume = None;
    }

    /// Where this agent leaves its history for a mid-turn save.
    pub fn history_slot(&self) -> HistorySlot {
        self.history_slot.clone()
    }

    /// Leave the history for whoever saves it mid-turn, and say so. `None` for
    /// a delegated agent, whose state nobody saves before its run settles.
    pub(crate) fn commit_history(&self) -> Option<AgentEvent> {
        if self.delegated {
            return None;
        }
        self.history_slot.publish(&self.messages);
        Some(AgentEvent::History {
            messages: self.messages.len(),
        })
    }

    /// A clone of the full message history (for saving a session).
    pub fn messages_owned(&self) -> Vec<ChatMessage> {
        (*self.messages).clone()
    }

    /// Replace the message history (for resuming a session).
    ///
    /// **The saved `messages[0]` is not restored — the system prompt is rebuilt.**
    /// A resume is a new session in a new process, and the whole prompt is
    /// regenerated every session by design (the section ordering is what makes
    /// that cache-safe). The saved copy is stale by construction: yesterday's
    /// date, the memory index and `AGENTS.md` as they were when the session was
    /// written, and — the reason this is a bug and not just staleness — bytes
    /// that no longer match the cache split the client computed for the prompt
    /// built in [`Agent::new`]. Installing saved text under a fresh offset puts
    /// the Anthropic `cache_control` breakpoint at the wrong byte and silently
    /// costs the stable-prefix cache hit.
    ///
    /// Only `messages[0]` is rewritten; the conversation itself — including the
    /// signed Anthropic thinking blocks a pending `tool_use` needs — is installed
    /// verbatim.
    pub fn set_messages(&mut self, messages: Vec<ChatMessage>) {
        self.set_acp_session(None);
        self.messages = Arc::new(messages);
        // A replaced conversation is a different history: a nudge cycle left
        // set for the one this replaces would silence the new one's first nudge.
        self.compaction_memory_nudge = None;
        // `refresh_system` re-gathers `AGENTS.md` and so recomputes
        // `project_docs_changed`. That flag means "a *new* conversation (`/new`)
        // picked up an edited file, tell the user" — a resume is not that event
        // and must not raise the notice, so restore whatever it was.
        let docs_changed = self.project_docs_changed;
        self.refresh_system();
        self.project_docs_changed = docs_changed;
    }

    /// Set this agent's gateway conversation id — the value its requests send
    /// as `x-opencode-session` to the OpenCode gateway and as
    /// `CommandCode-Session-Id` to Command Code. A frontend calls this with
    /// its durable on-disk session id once a session is reserved (and again on
    /// resume), so the id is stable across restarts; until then the id minted
    /// at construction stands (see the field docs).
    pub fn set_session_id(&mut self, id: String) {
        self.session_id = id;
        self.client.set_session_id(Some(self.session_id.clone()));
        self.ctx.session_id = Some(self.session_id.clone());
    }

    /// The gateway conversation id currently in force — the value sent as
    /// `x-opencode-session` (OpenCode) and `CommandCode-Session-Id` (Command
    /// Code). Exposed so a caller that mints or replaces it (or a test driving
    /// [`Self::clear`]) can assert what the agent and its client actually
    /// carry.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Append a user-role note to the history without running a turn. The
    /// TUI's `!command` shell escape records the command + its output this
    /// way, so the next model call sees what the user ran. It is marked
    /// [`MessageOrigin::Note`] until a request carries it.
    pub fn push_user_note(&mut self, text: impl Into<String>) {
        let mut note = ChatMessage::user(text);
        note.origin = MessageOrigin::Note;
        Arc::make_mut(&mut self.messages).push(note);
    }

    /// Mark every [`MessageOrigin::Note`] as carried by the request being made,
    /// and return where they are, for [`Self::unmark_notes`] should it fail.
    pub(crate) fn mark_notes_carried(&mut self) -> Vec<usize> {
        let notes: Vec<usize> = (0..self.messages.len())
            .filter(|&i| self.messages[i].origin == MessageOrigin::Note)
            .collect();
        for &i in &notes {
            Arc::make_mut(&mut self.messages)[i].origin = MessageOrigin::User;
        }
        notes
    }

    /// Take back [`Self::mark_notes_carried`]: its request failed.
    pub(crate) fn unmark_notes(&mut self, notes: &[usize]) {
        for &i in notes {
            Arc::make_mut(&mut self.messages)[i].origin = MessageOrigin::Note;
        }
    }

    /// Number of messages currently in history (including the system prompt).
    pub fn message_count(&self) -> usize {
        self.messages.len()
    }
}
