//! The host's one question queue and the broker that serves or fails it closed.

use std::sync::atomic::{
    AtomicU64,
    Ordering,
};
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
    /// The first valid answer was delivered and the ask closed.
    Answered,
    /// No pending ask has that id (already answered, cancelled or unknown).
    Unknown,
    /// The answer is not valid for this ask's options; the ask stays open.
    Invalid,
}

struct PendingEntry {
    ask: PendingAsk,
    reply: oneshot::Sender<AskReply>,
}

/// One host's ask channel plus the broker task draining it.
pub(super) struct AskBroker {
    queue: hrdr_tools::AskQueue,
    pending: Arc<Mutex<Vec<PendingEntry>>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl AskBroker {
    /// Create the host's one ask queue and a fail-closed broker that drops every
    /// request's reply sender immediately, so an `ask` call returns its
    /// no-interactive-user error instead of waiting.
    pub(super) fn start_fail_closed() -> Self {
        let (queue, mut receiver) = hrdr_tools::AskQueue::channel();
        let task = tokio::runtime::Handle::try_current().ok().map(|handle| {
            handle.spawn(async move {
                while let Some(request) = receiver.recv().await {
                    drop(request);
                }
            })
        });
        Self {
            queue,
            pending: Arc::new(Mutex::new(Vec::new())),
            task: Mutex::new(task),
        }
    }

    /// Create the host's one ask queue and an interactive broker that records
    /// every request as a pending ask and broadcasts it on the host event log.
    /// A valid [`Self::answer`] delivers the first reply; every other client
    /// receives `AskClosed`. Text is redacted with `secrets` before storing.
    pub(super) fn start_interactive(events: Arc<HostEvents>, secrets: Vec<String>) -> Self {
        let (queue, mut receiver) = hrdr_tools::AskQueue::channel();
        let pending = Arc::new(Mutex::new(Vec::new()));
        let state = Arc::clone(&pending);
        let next_id = Arc::new(AtomicU64::new(0));
        let task = tokio::runtime::Handle::try_current().ok().map(|handle| {
            let events = Arc::clone(&events);
            let secrets = secrets.clone();
            handle.spawn(async move {
                while let Some(request) = receiver.recv().await {
                    let id = AskId::new(next_id.fetch_add(1, Ordering::Relaxed) + 1);
                    let mut ask = PendingAsk {
                        id,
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

    /// Deliver the first valid answer for `id`. A duplicate, stale or
    /// unknown id is refused without touching the remaining asks; an option
    /// outside the ask's bounds leaves the ask open.
    pub(super) fn answer(&self, id: AskId, reply: AskReply) -> AnswerOutcome {
        let (sender, reply) = {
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
            (guard.remove(index).reply, reply)
        };
        // A dropped receiver means the tool future was cancelled; the ask
        // is settled all the same.
        let _ = sender.send(reply);
        AnswerOutcome::Answered
    }

    /// Settle every pending ask from `agent` as cancelled and report the ids
    /// whose `AskClosed` events the caller must emit.
    pub(super) fn settle_agent(&self, agent: &AgentRef) -> Vec<AskId> {
        let settled: Vec<PendingEntry> = {
            let mut guard = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            let (matched, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut *guard)
                .into_iter()
                .partition(|entry| entry.ask.agent == *agent);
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

/// Send the cancelled answer to each settled ask and return its id.
fn settle_entries(entries: Vec<PendingEntry>) -> Vec<AskId> {
    entries
        .into_iter()
        .map(|entry| {
            let _ = entry.reply.send(AskReply::Cancelled);
            entry.ask.id
        })
        .collect()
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
