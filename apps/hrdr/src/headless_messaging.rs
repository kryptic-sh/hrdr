//! Session messaging for a headless run (`hrdr run …`).
//!
//! The run registers for the length of its prompt's turn, so the user's other
//! sessions can find it and steer it while it works. Peer messages go straight
//! onto the agent's own mailbox, the same queue the prompt and every mid-turn
//! steer use. When the prompt's turn ends, admission closes and whatever the
//! mailbox already holds runs as further turns, so the command still ends:
//! nothing new can arrive, and the mailbox is bounded.

use std::sync::Arc;

use hrdr_agent::Mailbox;
use hrdr_agent::messaging::Messaging;

/// The session id for a headless run (`run-<pid>`), shared by IPC discovery and
/// the sub-agent transcript directory.
pub(crate) fn session_id() -> String {
    format!("run-{}", std::process::id())
}

pub(crate) struct HeadlessMessaging {
    runtime: Arc<Messaging>,
}

impl HeadlessMessaging {
    /// Register this run for discovery, named after its prompt. `None` when
    /// messaging is off; a failure to register is said on stderr and the run
    /// goes on without it.
    pub(crate) async fn start(
        enabled: bool,
        session_id: String,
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
            Messaging::start(directory, session_id, name, cwd, mailbox.clone()).await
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
        Some(Self { runtime })
    }

    /// Close admission once the prompt's turn is over. Returns whether the
    /// mailbox still holds a message to run as another turn.
    pub(crate) async fn next_turn(&self, mailbox: &Mailbox) -> bool {
        self.runtime.close().await;
        !mailbox.is_empty()
    }

    /// Peer messages the run ends without delivering: what the mailbox still
    /// holds. A send the mailbox refused was refused on the wire — the sender
    /// was told so — and never reached the mailbox, so it is not counted here.
    pub(crate) async fn finish(self) -> usize {
        self.runtime.close().await
    }
}
