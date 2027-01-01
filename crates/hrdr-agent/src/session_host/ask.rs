//! The host's one question queue and the broker that serves or fails it closed.

use std::sync::{
    Arc,
    Mutex,
    PoisonError,
};

use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::AgentRef;
use super::events::HostEvents;
use super::types::{
    AskId,
    AskKind,
    AskReply,
    PendingAsk,
    SessionEventBody,
};

/// The outcome of a client's answer to one pending ask.
pub(super) enum AnswerOutcome {
    /// The first valid answer was delivered to the waiting tool and the ask
    /// closed.
    Answered,
    /// A queued question was answered: the host delivers the answer to the
    /// asking agent as a message naming the question.
    QuestionAnswered { ask: PendingAsk, reply: AskReply },
    /// No pending ask has that id (already answered, cancelled or unknown).
    Unknown,
    /// The answer is not valid for this ask's options; the ask stays open.
    Invalid,
}

struct PendingEntry {
    ask: PendingAsk,
    /// The reply channel of a blocking ask (`Guardrail`, `ProviderPermission`).
    /// `None` for a queued question, whose tool call has already returned.
    reply: Option<oneshot::Sender<AskReply>>,
}

/// One host's ask channel plus the broker task draining it.
pub(super) struct AskBroker {
    queue: hrdr_tools::AskQueue,
    pending: Arc<Mutex<Vec<PendingEntry>>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl AskBroker {
    /// Create the host's one ask queue with no receiver behind it, so every
    /// send fails at once: an `ask` call returns its no-interactive-user error
    /// and a guardrail approval its blocked-command error, instead of queueing
    /// a question nobody can answer.
    pub(super) fn start_fail_closed() -> Self {
        let (queue, receiver) = hrdr_tools::AskQueue::channel();
        drop(receiver);
        Self {
            queue,
            pending: Arc::new(Mutex::new(Vec::new())),
            task: Mutex::new(None),
        }
    }

    /// Create the host's one ask queue and an interactive broker that records
    /// every request as a pending ask and broadcasts it on the host event log.
    /// A valid [`Self::answer`] delivers the first reply; every other client
    /// receives `AskClosed`. Text is redacted with `secrets` before storing.
    /// Ask ids are minted by the queue from `ids`, the session's id counter.
    pub(super) fn start_interactive(
        events: Arc<HostEvents>,
        secrets: Vec<String>,
        ids: hrdr_tools::SessionIds,
    ) -> Self {
        let (queue, mut receiver) = hrdr_tools::AskQueue::channel_with_ids(ids);
        let pending = Arc::new(Mutex::new(Vec::new()));
        let state = Arc::clone(&pending);
        let task = tokio::runtime::Handle::try_current().ok().map(|handle| {
            let events = Arc::clone(&events);
            let secrets = secrets.clone();
            handle.spawn(async move {
                while let Some(request) = receiver.recv().await {
                    let mut ask = PendingAsk {
                        id: AskId::new(request.id),
                        agent: request.agent.unwrap_or(AgentRef::Main),
                        kind: request.kind,
                        question: request.question,
                        options: request.options,
                    };
                    redact_pending_ask(&mut ask, &secrets);
                    {
                        let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                        guard.push(PendingEntry {
                            ask: ask.clone(),
                            reply: request.reply,
                        });
                    }
                    events.push(SessionEventBody::Ask { ask });
                }
            })
        });
        Self {
            queue,
            pending,
            task: Mutex::new(task),
        }
    }

    /// A clone of the queue installed on the host's agents.
    pub(super) fn queue(&self) -> hrdr_tools::AskQueue {
        self.queue.clone()
    }

    /// The pending asks as the snapshot reports them, in arrival order.
    pub(super) fn pending(&self) -> Vec<PendingAsk> {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|entry| entry.ask.clone())
            .collect()
    }

    /// Put questions a previous run left open back in the queue and announce
    /// each on the host event log, so a client attaching after the resume shows
    /// it the way a freshly asked question arrives. An ask whose id is already
    /// pending is left alone.
    pub(super) fn restore_questions(&self, asks: Vec<PendingAsk>, events: &HostEvents) {
        for ask in asks {
            {
                let mut guard = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
                if guard.iter().any(|entry| entry.ask.id == ask.id) {
                    continue;
                }
                guard.push(PendingEntry {
                    ask: ask.clone(),
                    reply: None,
                });
            }
            events.push(SessionEventBody::Ask { ask });
        }
    }

    /// Deliver the first valid answer for `id`. A duplicate, stale or
    /// unknown id is refused without touching the remaining asks; an option
    /// outside the ask's bounds leaves the ask open. A blocking ask's answer
    /// goes to the waiting tool; a queued question's answer comes back to the
    /// caller, which delivers it to the asking agent as a message.
    pub(super) fn answer(&self, id: AskId, reply: AskReply) -> AnswerOutcome {
        let (entry, reply) = {
            let mut guard = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(index) = guard.iter().position(|entry| entry.ask.id == id) else {
                return AnswerOutcome::Unknown;
            };
            let options = &guard[index].ask.options;
            let reply = match reply {
                AskReply::Chosen { option, .. } => {
                    if option == 0 || option > options.len() {
                        return AnswerOutcome::Invalid;
                    }
                    AskReply::Chosen {
                        option,
                        text: options[option - 1].clone(),
                    }
                }
                other => other,
            };
            (guard.remove(index), reply)
        };
        match entry.reply {
            // A dropped receiver means the tool future was cancelled; the ask
            // is settled all the same.
            Some(sender) => {
                let _ = sender.send(reply);
                AnswerOutcome::Answered
            }
            None => AnswerOutcome::QuestionAnswered {
                ask: entry.ask,
                reply,
            },
        }
    }

    /// Settle every pending blocking ask from `agent` as cancelled and report
    /// the ids whose `AskClosed` events the caller must emit. A queued
    /// question stays open: its tool call has already returned, and the user's
    /// answer still reaches the agent.
    pub(super) fn settle_agent(&self, agent: &AgentRef) -> Vec<AskId> {
        let settled: Vec<PendingEntry> = {
            let mut guard = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            let (matched, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut *guard)
                .into_iter()
                .partition(|entry| entry.reply.is_some() && entry.ask.agent == *agent);
            *guard = kept;
            matched
        };
        settle_entries(settled)
    }

    /// Settle every pending ask as cancelled and report their ids.
    pub(super) fn settle_all(&self) -> Vec<AskId> {
        let settled =
            std::mem::take(&mut *self.pending.lock().unwrap_or_else(PoisonError::into_inner));
        settle_entries(settled)
    }

    /// Abort the broker task, whose future owns the queue's receiver: no
    /// buffered request can be turned into a new `Ask` after this returns.
    pub(super) fn stop_task(&self) {
        let task = self
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(task) = task {
            task.abort();
        }
    }

    /// Abort the broker task and drop any pending reply sender, settling a
    /// waiting tool closed. Idempotent.
    pub(super) fn shutdown(&self) {
        self.stop_task();
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

/// Send the cancelled answer to each settled blocking ask and return its id.
/// A queued question has no waiting tool, so nothing is sent for it.
fn settle_entries(entries: Vec<PendingEntry>) -> Vec<AskId> {
    entries
        .into_iter()
        .map(|entry| {
            if let Some(sender) = entry.reply {
                let _ = sender.send(AskReply::Cancelled);
            }
            entry.ask.id
        })
        .collect()
}

/// The message the asking agent receives when the user settles a queued
/// question: it names the question and its id, so the model can place an
/// answer that arrives long after the turn it was asked in.
pub(super) fn question_answer_message(ask: &PendingAsk, reply: &AskReply) -> String {
    let id = ask.id;
    let question = &ask.question;
    match reply {
        AskReply::Chosen { option, text } => format!(
            "the user answered question#{id} (\"{question}\"): they chose option {option} of \
             {}: \"{text}\"",
            ask.options.len()
        ),
        AskReply::ChatAboutIt => format!(
            "the user wants to chat about question#{id} (\"{question}\"): they did not pick an \
             option — answer them in chat instead of acting"
        ),
        AskReply::Cancelled => format!(
            "the user dismissed question#{id} (\"{question}\") without answering. Do not assume \
             an answer — ask in chat, or continue without it"
        ),
    }
}

/// Redact known credentials from every user-visible field of one pending ask.
fn redact_pending_ask(ask: &mut PendingAsk, secrets: &[String]) {
    ask.question = crate::redact_secrets(&ask.question, secrets);
    for option in &mut ask.options {
        *option = crate::redact_secrets(option, secrets);
    }
    if let AskKind::Guardrail {
        command, reason, ..
    } = &mut ask.kind
    {
        *command = crate::redact_secrets(command, secrets);
        *reason = crate::redact_secrets(reason, secrets);
    }
}
