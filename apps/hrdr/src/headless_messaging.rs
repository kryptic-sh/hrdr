//! Session messaging for a headless run (`hrdr run …`).
//!
//! The run registers for the length of its prompt's turn, so the user's other
//! sessions can find it and message it while it works. Peer messages go straight
//! onto the agent's own mailbox, the same queue the prompt and every mid-turn
//! steer use. When the prompt's turn ends, cross-session admission closes and
//! accepted mailbox messages drain; same-session sub-agent messages and owed
//! background reports can still wake the main agent while background work
//! (sub-agents or other running rows that report by themselves) is active, and
//! it exits once that work's reports are delivered.

use std::sync::Arc;
use std::time::Duration;

use hrdr_agent::Mailbox;
use hrdr_agent::messaging::Messaging;

/// How often a headless run reports progress while waiting on background
/// work.
pub(crate) const HEADLESS_WAIT_HEARTBEAT_SECS: u64 = 30;

/// The session id for a headless run (`run-<pid>`), shared by IPC discovery and
/// the sub-agent transcript directory.
pub(crate) fn session_id() -> String {
    format!("run-{}", std::process::id())
}

pub(crate) struct HeadlessMessaging {
    runtime: Arc<Messaging>,
    _tx: tokio::sync::watch::Sender<Option<Arc<Messaging>>>,
    view: tokio::sync::watch::Receiver<Option<Arc<Messaging>>>,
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
        let (tx, view) = tokio::sync::watch::channel(Some(Arc::clone(&runtime)));
        Some(Self {
            runtime,
            _tx: tx,
            view,
        })
    }

    /// The live runtime view for the main agent's cross-session messaging tools.
    pub(crate) fn view(&self) -> tokio::sync::watch::Receiver<Option<Arc<Messaging>>> {
        self.view.clone()
    }

    /// Close admission once the prompt's turn is over.
    pub(crate) async fn next_turn(&self) {
        self.runtime.close().await;
    }

    /// Peer messages the run ends without delivering: what the mailbox still
    /// holds. A send the mailbox refused was refused on the wire — the sender
    /// was told so — and never reached the mailbox, so it is not counted here.
    pub(crate) async fn finish(self) -> usize {
        self.runtime.close().await
    }
}

fn format_wait_elapsed(d: Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {}s", secs / 60, secs % 60)
    }
}

/// One progress line for a headless wait: elapsed time, then the active work
/// labels the session reported, or `background work` if none are named.
pub(crate) fn format_heartbeat_line(elapsed: Duration, active: &[String]) -> String {
    let body = if active.is_empty() {
        "background work".to_string()
    } else {
        active.join(", ")
    };
    format!("waiting {} — {body}", format_wait_elapsed(elapsed))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::format_heartbeat_line;

    #[test]
    fn format_heartbeat_line_formats_elapsed_and_active_work() {
        assert_eq!(
            format_heartbeat_line(Duration::from_secs(45), &["sub-agent #7 coder".into()]),
            "waiting 45s — sub-agent #7 coder"
        );
        assert_eq!(
            format_heartbeat_line(
                Duration::from_secs(90),
                &["sub-agent #7 coder".into(), "sub-agent #8 reviewer".into()]
            ),
            "waiting 1m 30s — sub-agent #7 coder, sub-agent #8 reviewer"
        );
        assert_eq!(
            format_heartbeat_line(Duration::from_secs(90), &[]),
            "waiting 1m 30s — background work"
        );
        assert_eq!(
            format_heartbeat_line(
                Duration::from_secs(12),
                &["command #42 shell: cargo test".into()]
            ),
            "waiting 12s — command #42 shell: cargo test"
        );
    }
}
