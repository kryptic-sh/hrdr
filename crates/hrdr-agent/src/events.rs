use std::sync::{
    MutexGuard,
    PoisonError,
};

use super::*;

/// Where the session agent leaves its history at each
/// [`AgentEvent::History`], for the frontend that saves it mid-turn: the turn
/// holds the agent's lock, so the frontend cannot read the history itself.
///
/// One place, overwritten by each commit and emptied by the reader, so at most
/// one snapshot is ever held. Nothing is published until a reader arms it.
#[derive(Clone, Default)]
pub struct HistorySlot(Arc<Mutex<SlotState>>);

#[derive(Default)]
struct SlotState {
    armed: bool,
    latest: Option<Arc<Vec<ChatMessage>>>,
}

impl HistorySlot {
    fn state(&self) -> MutexGuard<'_, SlotState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ask for snapshots from now on: a reader that will [`Self::take`] them.
    /// A snapshot left for an earlier reader is dropped.
    pub fn arm(&self) {
        let stale = {
            let mut state = self.state();
            state.armed = true;
            state.latest.take()
        };
        drop(stale);
    }

    /// Replace the held snapshot, when a reader wants one. It shares the
    /// history: the history is copied only if it changes before the reader has
    /// taken and dropped this.
    pub fn publish(&self, messages: &Arc<Vec<ChatMessage>>) {
        let replaced = {
            let mut state = self.state();
            if !state.armed {
                return;
            }
            state.latest.replace(Arc::clone(messages))
        };
        // Outside the lock: the last handle on a history frees all of it.
        drop(replaced);
    }

    /// The newest snapshot not yet taken.
    pub fn take(&self) -> Option<Arc<Vec<ChatMessage>>> {
        self.state().latest.take()
    }
}

/// Events emitted as a turn progresses.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    /// A streamed delta of model "thinking" (reasoning channel).
    Reasoning(String),
    /// A streamed delta of assistant text.
    Text(String),
    /// A tool call is about to run.
    ToolStart {
        id: String,
        name: String,
        args: String,
    },
    /// A chunk of live output streamed by a running tool (e.g. `bash`).
    ToolOutput { id: String, chunk: String },
    /// A tool call finished.
    ToolEnd {
        id: String,
        name: String,
        result: String,
        ok: bool,
    },
    /// Token usage and timing for the model call that just finished — one per
    /// round, emitted the instant its stream drains. Token counts are the
    /// server's when it reports any, an estimate otherwise.
    Usage {
        prompt_tokens: u32,
        completion_tokens: u32,
        /// Milliseconds this round spent *generating*: from its first streamed
        /// byte of any kind — text, reasoning, or tool-call arguments — to the
        /// end of its stream. Measured where the stream is drained, because
        /// that is the only place the tool-call-only rounds are visible: they
        /// emit no `Text`/`Reasoning` event at all, so a clock driven by events
        /// alone would count their tokens with none of their time.
        ///
        /// The prefill before that first byte is deliberately excluded — it is
        /// the wait that grows with context and it produces nothing, so leaving
        /// it in is what makes a long turn look like a slowing model.
        decode_ms: u32,
        /// Prompt tokens served from the prompt cache (a cache hit), if reported.
        cached_prompt_tokens: Option<u32>,
        /// Prompt tokens *written* into the cache on this call, if reported.
        /// Travels alongside the read count because the counters need both: a
        /// turn that writes the cache and reads nothing is the first turn of a
        /// session, not a broken cache.
        cache_creation_tokens: Option<u32>,
        /// Completion tokens spent on reasoning/thinking, if reported.
        reasoning_tokens: Option<u32>,
        /// Estimated USD for this call, when the models.dev catalog prices the
        /// model (cached prompt tokens get the cache-read discount). `None`
        /// for an unpriced model (e.g. a local server) and for every ACP turn,
        /// whose agent reports no cost. An agent's own spend is the sum of
        /// these (`AgentUsage::own_cost_usd`).
        cost_usd: Option<f64>,
        /// Estimated USD spent this session so far — this agent's calls plus
        /// every delegated sub-agent's (they share the counter). `None` until
        /// any call has been priced.
        session_cost_usd: Option<f64>,
        /// `true` once some call this session ran on an unpriced model and was
        /// excluded from `session_cost_usd` (only under `allow_unpriced`). A
        /// frontend showing the total must then flag it a floor (`≥ $X`), never
        /// a complete-looking figure.
        cost_partial: bool,
        /// The provider's own rate-limit/quota report for the call that just
        /// finished, when its response carried one ([`crate::RateLimits`]).
        /// Only the native Anthropic backend reports this; every other endpoint
        /// leaves it `None`, which is "no quota known", not "none left".
        rate_limits: Option<crate::RateLimits>,
        /// The account's own quota report as it stood after the call (plan
        /// windows, credits, tier — [`crate::QuotaReport`]): the ChatGPT/Codex
        /// backend's, or the limits an OpenCode Go endpoint refused calls
        /// for. `None` is "no quota known".
        quota: Option<std::sync::Arc<crate::QuotaReport>>,
    },
    /// The account's quota report as it stood after a model call that failed,
    /// which emits no [`Self::Usage`]: how a limit named by the refusal itself
    /// (an OpenCode Go 429) reaches the counters. Replaces the report the same
    /// way `Usage`'s `quota` does.
    Quota(Option<std::sync::Arc<crate::QuotaReport>>),
    /// The session agent committed its history: after a completed tool round
    /// (every result committed, no dangling `tool_calls`), and wherever else it
    /// must be durable before the turn goes on. `messages` is its length.
    ///
    /// The history itself is not carried, since every log that keeps this event
    /// would keep a copy of it: a frontend that saves mid-turn takes it from the
    /// agent's [`HistorySlot`]. A delegated agent sends none.
    History { messages: usize },
    /// An out-of-band notice from the agent (e.g. a retry or auto-compaction),
    /// surfaced to the user as a system line.
    Notice(String),
    /// The agent is waiting out a retry and will try again when the wait ends.
    ///
    /// A live status rather than a transcript row: the wait is the thing the
    /// reader wants to see move, so a frontend with a ticking line counts it
    /// down and drops it when it runs out, and one that prints lines shows
    /// [`RetryNotice::message`] once. See [`RetryNotice`].
    Retry(RetryNotice),
    /// A steering message (submitted mid-turn) was just delivered into the
    /// conversation — the frontend shows it as a user message at this point, so
    /// display order matches the model's view.
    Steered(String),
    /// A verified peer message delivered into the model's context: main↔main,
    /// sub-agent→own main, or sibling↔sibling. Attributed to its sender, not
    /// human input.
    PeerDelivered { sender: PeerIdentity, text: String },
    /// An observational entry of a relayed peer message recorded on the main
    /// agent's transcript: a sibling DM between sub-agents, or a sub-agent's
    /// message to its own main agent. Never pushed into the main mailbox itself.
    PeerRelayed {
        from: String,
        to: String,
        text: String,
    },
    /// The agent's TODO list was changed by `todo_create` or `todo_update`, or
    /// replaced by an ACP plan update. Carries the full
    /// new list so a frontend or event log reader can see the state without
    /// reaching into the shared Arc.
    TodoUpdated(Vec<hrdr_tools::TodoItem>),
    /// The model produced a final answer with no further tool calls.
    TurnDone,
}

/// Why a turn ended, for a caller that reports the outcome rather than just
/// that it finished (`hrdr run --json`'s `done.reason`, the exit status).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum TurnEndReason {
    /// The model finished within its tool-round budget.
    #[default]
    Completed,
    /// The `max_steps` tool-round budget ran out and the model was asked to
    /// wrap up.
    MaxSteps,
}

impl TurnEndReason {
    /// The stable label shared by the `--json` `done.reason` and the docs.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::MaxSteps => "max_steps",
        }
    }
}

/// One message waiting to reach an agent: what the model will read, and what the
/// user actually typed.
///
/// They differ — `@file` mentions are expanded for the model, and the expansion can
/// be an entire file. The reader must see what they wrote, not the blob.
///
/// Both live on the *queue*, because the queue is the agent's: a frontend used to
/// keep a second, parallel queue of the display strings and pop the two in lockstep
/// by hand, which is a drift waiting to happen (and left the displayed text
/// depending on which side consumed first).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Steer {
    /// What is pushed into the conversation — `@file`-expanded.
    pub sent: String,
    /// What the user typed, for display.
    pub display: String,
    /// Images/PDFs that ride **beside** `sent` rather than inside it: an `@shot.png`
    /// mention becomes bytes on the user message, not text. Empty for every
    /// text-only message, which is all of them until a frontend attaches one.
    pub attachments: Vec<hrdr_llm::media::Attachment>,
}

impl Steer {
    /// A message whose sent and displayed forms are the same.
    pub fn plain(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            display: text.clone(),
            sent: text,
            attachments: Vec::new(),
        }
    }

    pub fn new(sent: impl Into<String>, display: impl Into<String>) -> Self {
        Self {
            sent: sent.into(),
            display: display.into(),
            attachments: Vec::new(),
        }
    }

    /// The same message, carrying `attachments` to the model.
    pub fn with_attachments(mut self, attachments: Vec<hrdr_llm::media::Attachment>) -> Self {
        self.attachments = attachments;
        self
    }

    /// The same message carrying `attachments`, with the block that NAMES them
    /// appended to `sent` — for a caller that has bytes and no text mentioning
    /// them.
    ///
    /// Every dialect renders attachments *before* the message text, so without
    /// this block the receiving model is shown pictures with nothing tying them
    /// to file names, and "the screenshot" in the brief has no referent it can
    /// resolve. Numbered per kind ("Image 1", "Document 1"), matching the order
    /// the blocks render in.
    ///
    /// `display` is left alone: it is what a human wrote (or, for a delegation,
    /// what the model wrote), and a frontend showing them the label block would
    /// be showing them text they did not write.
    ///
    /// **This is the only renderer of that block.** The user's own `@shot.png`
    /// path arrives here too, through `hrdr_app::Outgoing::into_steer` a crate
    /// above — a message the main agent sends to a sub-agent is a message from
    /// the user in lieu of the user, so it is built by this, not by a second
    /// implementation that happens to agree today.
    pub fn with_labelled_attachments(
        mut self,
        attachments: Vec<hrdr_llm::media::Attachment>,
    ) -> Self {
        if attachments.is_empty() {
            return self;
        }
        self.sent.push_str("\n\n--- Attached files ---\n");
        let (mut images, mut docs) = (0, 0);
        for a in &attachments {
            let label = if a.media_type().is_image() {
                images += 1;
                format!("Image {images}")
            } else {
                docs += 1;
                format!("Document {docs}")
            };
            // The filename is the basename of an attached file — attacker-
            // controlled on a repo the user cloned or audited, and `\n`/`\r`
            // are legal in POSIX filenames. Rendered raw it could smuggle a
            // fake turn boundary or an instruction paragraph into the sub-
            // agent's opening message, framed as a fact (a name), not as file
            // content. Escaping keeps the label a single opaque line: control
            // characters become their visible `\n`-style spellings (no real
            // newline survives to open a boundary), and a backtick is doubled
            // so the name cannot break out of its quote.
            let name = a
                .filename()
                .chars()
                .map(|c| match c {
                    '\n' => "\\n".to_string(),
                    '\r' => "\\r".to_string(),
                    '\t' => "\\t".to_string(),
                    '`' => "``".to_string(),
                    c if c.is_control() => {
                        format!("\\x{:02x}", c as u32)
                    }
                    c => c.to_string(),
                })
                .collect::<String>();
            self.sent.push_str(&format!("{label}: `{name}`\n"));
        }
        self.attachments = attachments;
        self
    }
}
