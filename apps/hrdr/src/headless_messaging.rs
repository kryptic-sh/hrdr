//! Session messaging for a headless run (`hrdr run …`).
//!
//! The run registers for the length of its prompt's turn, so the user's other
//! sessions can find it and steer it while it works. Peer messages join the
//! turn one at a time on its steering queue. When the prompt's turn ends,
//! admission closes and whatever was already accepted runs as further turns, so
//! the command still ends: nothing new can arrive, and the inbox is bounded.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use hrdr_agent::messaging::{Messaging, SendStatus};
use hrdr_agent::{Envelope, Mailbox};

pub(crate) struct HeadlessMessaging {
    runtime: Arc<Messaging>,
    /// Messages the mailbox refused after the inbox had already handed them out.
    /// Counted into [`Self::finish`]'s total, so the exit report includes them.
    refused: Arc<AtomicUsize>,
}

impl HeadlessMessaging {
    /// Register this run for discovery, named after its prompt. `None` when
    /// messaging is off; a failure to register is said on stderr and the run
    /// goes on without it.
    pub(crate) async fn start(
        enabled: bool,
        cwd: &std::path::Path,
        prompt: &str,
        mailbox: &Arc<Mailbox>,
        quiet: bool,
    ) -> Option<Self> {
        if !enabled {
            return None;
        }
        let cwd = cwd.display().to_string();
        let name = hrdr_agent::session_name_from(&[hrdr_agent::Message::user(prompt)])
            .unwrap_or_else(|| hrdr_agent::default_session_name(&cwd));
        let started = async {
            let directory = hrdr_tools::local_ipc::UserDirectory::open()?;
            Messaging::start(directory, format!("run-{}", std::process::id()), name, cwd).await
        }
        .await;
        let runtime = match started {
            Ok(runtime) => Arc::new(runtime),
            Err(error) => {
                if !quiet {
                    crate::chrome_line(
                        crossterm::style::Color::DarkGrey,
                        &format!("[session messaging unavailable: {error}]"),
                        "",
                    );
                }
                return None;
            }
        };
        let refused = Arc::new(AtomicUsize::new(0));
        let forwarder = runtime.clone();
        let mailbox = mailbox.clone();
        let forwarder_refused = Arc::clone(&refused);
        tokio::spawn(async move {
            while forwarder.is_open() {
                forwarder.arrival().await;
                feed(&forwarder, &mailbox, &forwarder_refused);
            }
        });
        Some(Self { runtime, refused })
    }

    /// Close admission once the prompt's turn is over, then hand the agent the
    /// next accepted message. Returns whether there is another turn to run.
    pub(crate) async fn next_turn(&self, mailbox: &Mailbox) -> bool {
        self.runtime.close().await;
        feed(&self.runtime, mailbox, &self.refused);
        !mailbox.is_empty()
    }

    /// Accepted messages the run ends without delivering — what the inbox still
    /// holds when a turn failed and the run stopped early, plus any the mailbox
    /// refused after the inbox had handed them out.
    pub(crate) async fn finish(self) -> usize {
        undelivered(self.runtime.close().await, &self.refused)
    }
}

/// Move one accepted message onto the agent's mailbox, unless one is already
/// waiting there: the rest stay in the bounded inbox until the agent reads it.
///
/// A send the mailbox refuses is counted rather than dropped in silence, so the
/// run's exit report says it was not delivered.
fn feed(runtime: &Messaging, mailbox: &Mailbox, refused: &AtomicUsize) {
    if mailbox
        .snapshot()
        .iter()
        .any(|envelope| envelope.from.is_peer())
    {
        return;
    }
    if let Some(steer) = runtime.dequeue() {
        note_refusal(mailbox.send(Envelope::from_steer(steer)), refused);
    }
}

/// Count a delivery the mailbox refused, so it joins [`undelivered`] instead of
/// disappearing.
fn note_refusal(status: SendStatus, refused: &AtomicUsize) {
    if status != SendStatus::Accepted {
        refused.fetch_add(1, Ordering::Relaxed);
    }
}

/// The run's undelivered total: what the inbox still holds, plus what the
/// mailbox refused after the inbox handed a message out.
fn undelivered(inbox_leftovers: usize, refused: &AtomicUsize) -> usize {
    inbox_leftovers + refused.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::{SendStatus, note_refusal, undelivered};

    #[test]
    fn a_refused_send_counts_as_undelivered_at_exit() {
        let refused = std::sync::atomic::AtomicUsize::new(0);
        assert_eq!(
            undelivered(3, &refused),
            3,
            "the inbox leftovers alone are reported"
        );

        note_refusal(SendStatus::Accepted, &refused);
        assert_eq!(
            undelivered(3, &refused),
            3,
            "an accepted message is delivered, not undelivered"
        );

        note_refusal(SendStatus::QueueFull, &refused);
        note_refusal(SendStatus::Unavailable, &refused);
        assert_eq!(
            undelivered(3, &refused),
            5,
            "every refused message joins the exit report"
        );
    }
}
