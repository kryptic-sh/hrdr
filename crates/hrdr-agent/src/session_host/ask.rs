//! The host's one question queue and the broker that fails asks closed.

use std::sync::{
    Mutex,
    PoisonError,
};

use tokio::task::JoinHandle;

/// One host's ask channel plus the broker task draining it.
pub(super) struct AskBroker {
    queue: hrdr_tools::AskQueue,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl AskBroker {
    /// Create the host's one ask queue and a fail-closed broker that drops every
    /// request's reply sender immediately, so an `ask` call returns its
    /// no-interactive-user error instead of waiting.
    pub(super) fn start_fail_closed() -> Self {
        let (queue, mut receiver) = hrdr_tools::AskQueue::channel();
        let task = tokio::spawn(async move {
            while let Some(request) = receiver.recv().await {
                drop(request);
            }
        });
        Self {
            queue,
            task: Mutex::new(Some(task)),
        }
    }

    /// A clone of the queue installed on the host's agents.
    pub(super) fn queue(&self) -> hrdr_tools::AskQueue {
        self.queue.clone()
    }

    /// Abort the broker task, whose future owns the queue's receiver: the
    /// request it is holding fails closed when dropped, and later asks find
    /// the receiver gone and return their no-interactive-user error. Idempotent.
    pub(super) fn shutdown(&self) {
        let task = self
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(task) = task {
            task.abort();
        }
    }
}
