//! Session messaging for a headless run (`hrdr run …`).
//!
//! The run registers for the length of its prompt's turn, so the user's other
//! sessions can find it and message it while it works. Peer messages go straight
//! onto the agent's own mailbox, the same queue the prompt and every mid-turn
//! steer use. When the prompt's turn ends, cross-session admission closes and
//! accepted mailbox messages drain; same-session sub-agent messages and owed
//! background reports can still wake the main agent while a sub-agent is active,
//! and it exits once that bounded work is delivered.

use std::sync::Arc;
use std::time::Duration;

use hrdr_agent::messaging::Messaging;
use hrdr_agent::{AgentEvent, AgentRegistry, MAIN_KEY, Mailbox};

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

/// Whether the main agent has something to process right now: a queued main
/// mailbox message, or a finished background report that a turn's
/// `drain_background` will fold in.
pub(crate) fn main_has_deliverable_work(
    mailbox: &Mailbox,
    background_tasks: &std::sync::Mutex<Vec<hrdr_tools::BackgroundTask>>,
) -> bool {
    !mailbox.is_empty()
        || background_tasks
            .lock()
            .map(|tasks| tasks.iter().any(hrdr_tools::report_is_owed))
            .unwrap_or(false)
}

/// Whether any background sub-agent still has work that can produce a report
/// or message for the main agent: a running turn, a retained sub-agent with a
/// queued follow-up, or a settle whose report has not been published yet
/// (`linger` armed with `delivered == false`).
fn has_active_subagent_work(registry: &AgentRegistry) -> bool {
    registry.has_running_subagent()
        || registry.with(|entries| {
            entries.iter().any(|entry| {
                entry.key != MAIN_KEY
                    && (entry.running
                        || !entry.mailbox.is_empty()
                        || (entry.retention.linger.is_some() && !entry.delivered))
            })
        })
}

/// Wait until the main agent has deliverable work or no background sub-agent
/// work remains. `main_wake` wakes it as soon as a sub-agent message is
/// accepted; a short poll notices a sub-agent settling (which publishes an owed
/// report or queues a retained follow-up) without needing a notify per state
/// transition, so the headless run still exits promptly once nothing is left.
pub(crate) async fn wait_for_main_work(
    mailbox: &Mailbox,
    registry: &AgentRegistry,
    background_tasks: &std::sync::Mutex<Vec<hrdr_tools::BackgroundTask>>,
    main_wake: &tokio::sync::Notify,
) {
    const POLL_INTERVAL: Duration = Duration::from_millis(25);
    loop {
        if main_has_deliverable_work(mailbox, background_tasks)
            || !has_active_subagent_work(registry)
        {
            return;
        }
        let notified = main_wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if main_has_deliverable_work(mailbox, background_tasks)
            || !has_active_subagent_work(registry)
        {
            return;
        }
        tokio::select! {
            _ = &mut notified => {}
            _ = tokio::time::sleep(POLL_INTERVAL) => {}
        }
    }
}

/// Drains the headless main entry's recorded notices (`PeerRelayed` from
/// `register_headless_main`'s `MAIN_KEY` event log, plus `PeerDelivered` events
/// recorded by the run's event sink), returning them in order and compacting
/// the log behind the cursor.
pub(crate) struct MainNoticeSink {
    registry: AgentRegistry,
    cursor: usize,
}

impl MainNoticeSink {
    pub(crate) fn new(registry: AgentRegistry) -> Self {
        Self {
            registry,
            cursor: 0,
        }
    }

    pub(crate) fn drain_notices(&mut self) -> Vec<AgentEvent> {
        let Some((events, next)) = self.registry.events_since(MAIN_KEY, self.cursor) else {
            return Vec::new();
        };
        self.cursor = next;
        self.registry.compact(MAIN_KEY, next);
        events
            .into_iter()
            .filter(|event| {
                matches!(
                    event,
                    AgentEvent::PeerRelayed { .. } | AgentEvent::PeerDelivered { .. }
                )
            })
            .collect()
    }
}
