//! Session messaging: publish this session to the user's other hrdr sessions,
//! keep its registration in step with the session, and deliver what peers send.
//!
//! Peer messages wait in the runtime's bounded inbox until the agent can take
//! them. An idle agent is woken by one; a busy agent gets one at a time on its
//! steering queue, the next only once the agent has read the last, so the
//! inbox's byte and count limits still bound everything waiting for it.

use super::messaging_tools::{MessageSessionTool, SessionsTool};
use super::*;

fn trace_origin() -> std::time::Instant {
    static ORIGIN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    *ORIGIN.get_or_init(std::time::Instant::now)
}

fn messaging_trace_path() -> Option<&'static std::path::Path> {
    static PATH: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        std::env::var_os("HRDR_MESSAGING_TRACE_FILE")
            .filter(|value| !value.is_empty())
            .map(std::path::PathBuf::from)
    })
    .as_deref()
}

fn trace_wake_to(path: Option<&std::path::Path>, event: impl std::fmt::Display) {
    let Some(path) = path else {
        return;
    };
    use std::io::Write as _;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let elapsed_ms = trace_origin().elapsed().as_millis();
        let _ = writeln!(file, "pid={} +{elapsed_ms}ms {event}", std::process::id());
    }
}

/// Append a timestamped wake-loop diagnostic line when `HRDR_MESSAGING_TRACE_FILE`
/// is set; zero-overhead no-op when unset.
pub(crate) fn trace_wake(event: impl std::fmt::Display) {
    trace_wake_to(messaging_trace_path(), event);
}

/// What a registration publishes: the session id peers address, and the name
/// and working directory they are shown.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Published {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) cwd: String,
}

/// A started runtime and the registration it currently publishes.
pub(crate) struct ActiveMessaging {
    runtime: Arc<hrdr_agent::messaging::Messaging>,
    /// What was last published, or last attempted if that failed.
    published: Published,
    /// Published under [`provisional_session_id`], before the session had an id.
    provisional: bool,
    refreshing: bool,
}

/// The id a session is published under before it has one of its own. Its id is
/// minted from the first message, and its auto-name follows `session_naming`
/// (the directory's basename by default, the first user turn under `msg`); until
/// then it is still a running session other sessions can find and message.
pub(crate) fn provisional_session_id() -> String {
    format!("new-{}", std::process::id())
}

/// How long after a failed start the first retry waits. Each further failure
/// for the same id doubles it, up to [`MAX_START_RETRY_DELAY`].
const START_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(5);
/// The longest wait between retries of a start that keeps failing.
const MAX_START_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(300);

/// A start that failed, and when to try that id again.
struct FailedStart {
    id: String,
    retry_at: std::time::Instant,
    /// The wait that produced `retry_at`; the next failure doubles it.
    delay: std::time::Duration,
}

/// The messaging lifecycle for the session's main agent.
pub(crate) struct MessagingState {
    enabled: bool,
    active: Option<ActiveMessaging>,
    /// Publishes the active runtime to the model's messaging tools.
    slot: tokio::sync::watch::Sender<Option<Arc<hrdr_agent::messaging::Messaging>>>,
    /// The session id a start is in flight for.
    starting: Option<String>,
    /// The last start that failed. A session that is not published cannot be
    /// found, so the start is retried, backing off, rather than given up.
    failed: Option<FailedStart>,
    /// The wait before the first retry; a test shortens it.
    first_retry_delay: std::time::Duration,
    /// Starts to fail before trying, so a test can drive the retry.
    #[cfg(test)]
    pub(crate) fail_next_starts: usize,
    /// Peer messages dropped by the closing runtime at exit, reported once the
    /// terminal is restored.
    pub(crate) undelivered_on_exit: usize,
    /// When wake tracing is enabled, log the next `maybe_deliver_peer` decision
    /// even if the inbox appears empty (e.g. right after `PeerReady` or
    /// `MessagingStarted`).
    trace_next_delivery: bool,
}

impl MessagingState {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            active: None,
            slot: tokio::sync::watch::Sender::new(None),
            starting: None,
            failed: None,
            first_retry_delay: START_RETRY_DELAY,
            #[cfg(test)]
            fail_next_starts: 0,
            undelivered_on_exit: 0,
            trace_next_delivery: false,
        }
    }

    /// Give the agent the tools that list and message other sessions. Only the
    /// interactive main agent gets them (see `Agent::register_tool`).
    pub(crate) fn register_tools(&self, agent: &mut Agent) {
        if !self.enabled {
            return;
        }
        agent.register_tool(Arc::new(SessionsTool {
            view: self.slot.subscribe(),
        }));
        agent.register_tool(Arc::new(MessageSessionTool {
            view: self.slot.subscribe(),
        }));
    }

    fn set_active(&mut self, active: Option<ActiveMessaging>) {
        self.slot
            .send_replace(active.as_ref().map(|active| active.runtime.clone()));
        self.active = active;
    }

    fn take_active(&mut self) -> Option<ActiveMessaging> {
        let active = self.active.take();
        self.set_active(None);
        active
    }

    #[cfg(test)]
    pub(crate) fn is_active(&self) -> bool {
        self.active.is_some()
    }

    #[cfg(test)]
    pub(crate) fn is_starting(&self) -> bool {
        self.starting.is_some()
    }

    #[cfg(test)]
    pub(crate) fn set_first_retry_delay(&mut self, delay: std::time::Duration) {
        self.first_retry_delay = delay;
    }

    #[cfg(test)]
    pub(crate) fn view(&self) -> super::messaging_tools::MessagingView {
        self.slot.subscribe()
    }

    /// Accepted peer messages the agent has not been handed yet.
    #[cfg(test)]
    pub(crate) fn pending(&self) -> usize {
        self.active
            .as_ref()
            .map_or(0, |active| active.runtime.pending())
    }
}

impl App {
    pub(crate) fn messaging_trace_enabled() -> bool {
        messaging_trace_path().is_some()
    }

    pub(crate) fn trace_messaging_wake(event: impl std::fmt::Display) {
        trace_wake(event);
    }

    pub(crate) fn messaging_pending_count(&self) -> usize {
        self.messaging
            .active
            .as_ref()
            .map_or(0, |active| active.runtime.pending())
    }

    pub(crate) fn trace_messaging_turn_msg(&mut self, msg: &TurnMsg) -> bool {
        match msg {
            TurnMsg::MessagingStarted(published, provisional, result) => {
                self.messaging.trace_next_delivery = true;
                trace_wake(format_args!(
                    "run_loop wake MessagingStarted id={} provisional={provisional} ok={}",
                    published.id,
                    result.is_ok()
                ));
                true
            }
            TurnMsg::MessagingRefreshed(_, published, provisional, result) => {
                trace_wake(format_args!(
                    "run_loop wake MessagingRefreshed id={} provisional={provisional} ok={}",
                    published.id,
                    result.is_ok()
                ));
                true
            }
            TurnMsg::PeerReady => {
                self.messaging.trace_next_delivery = true;
                trace_wake("run_loop wake PeerReady");
                true
            }
            TurnMsg::MessagingRetry => {
                self.messaging.trace_next_delivery = true;
                trace_wake("run_loop wake MessagingRetry");
                true
            }
            _ => false,
        }
    }

    /// What this session should be published as now, and whether that id is
    /// the provisional one.
    fn wanted_registration(&self) -> (Published, bool) {
        let (id, provisional) = match self.state().id.clone() {
            Some(id) => (id, false),
            None => (provisional_session_id(), true),
        };
        let published = Published {
            name: published_name(&self.state().name, &id),
            cwd: self.dir_cwd.display().to_string(),
            id,
        };
        (published, provisional)
    }

    /// Bring the published registration in line with the session: start it as
    /// the app opens, rotate it when the session is replaced, and refresh the id,
    /// name and working directory peers see when any of them changes.
    ///
    /// A session with no id yet is published under [`provisional_session_id`].
    /// When its first message mints the real id, the same registration is
    /// renamed rather than rotated: it is the same conversation, so the endpoint
    /// and any message already waiting in its inbox carry over.
    pub(crate) fn sync_messaging(&mut self) {
        if !self.messaging.enabled {
            return;
        }
        let (wanted, provisional) = self.wanted_registration();
        if self
            .messaging
            .active
            .as_ref()
            .is_some_and(|active| !active.provisional && active.published.id != wanted.id)
        {
            let previous = self.messaging.take_active().expect("checked above");
            trace_wake(format_args!(
                "sync_messaging rotate old_id={} new_id={}",
                previous.published.id, wanted.id
            ));
            self.close_messaging(previous);
        }
        if let Some(active) = self.messaging.active.as_mut() {
            if active.refreshing || active.published == wanted {
                return;
            }
            active.refreshing = true;
            trace_wake(format_args!(
                "sync_messaging refresh id={} provisional={provisional}",
                wanted.id
            ));
            let runtime = active.runtime.clone();
            let tx = self.tx.clone();
            tokio::spawn(async move {
                let Published { id, name, cwd } = wanted.clone();
                let result = runtime.refresh(id, name, cwd).await;
                let _ = tx
                    .send(TurnMsg::MessagingRefreshed(
                        runtime,
                        wanted,
                        provisional,
                        result.map_err(|error| error.to_string()),
                    ))
                    .await;
            });
            return;
        }
        let waiting_to_retry = self.messaging.failed.as_ref().is_some_and(|failed| {
            failed.id == wanted.id && std::time::Instant::now() < failed.retry_at
        });
        if self.messaging.starting.is_some() || waiting_to_retry {
            return;
        }
        self.messaging.starting = Some(wanted.id.clone());
        trace_wake(format_args!(
            "sync_messaging start id={} provisional={provisional}",
            wanted.id
        ));
        let tx = self.tx.clone();
        #[cfg(test)]
        if self.messaging.fail_next_starts > 0 {
            self.messaging.fail_next_starts -= 1;
            tokio::spawn(async move {
                let _ = tx
                    .send(TurnMsg::MessagingStarted(
                        wanted,
                        provisional,
                        Err("injected start failure".to_string()),
                    ))
                    .await;
            });
            return;
        }
        tokio::spawn(async move {
            let Published { id, name, cwd } = wanted.clone();
            let result = async {
                let directory = hrdr_tools::local_ipc::UserDirectory::open()?;
                hrdr_agent::messaging::Messaging::start(directory, id, name, cwd).await
            }
            .await;
            let _ = tx
                .send(TurnMsg::MessagingStarted(
                    wanted,
                    provisional,
                    result.map(Arc::new).map_err(|error| error.to_string()),
                ))
                .await;
        });
    }

    pub(crate) fn on_messaging_started(
        &mut self,
        published: Published,
        provisional: bool,
        result: Result<Arc<hrdr_agent::messaging::Messaging>, String>,
    ) {
        if self.messaging.starting.as_ref() == Some(&published.id) {
            self.messaging.starting = None;
        }
        let trace_enabled = messaging_trace_path().is_some();
        if trace_enabled {
            self.messaging.trace_next_delivery = true;
        }
        match result {
            Ok(runtime) => {
                let active = ActiveMessaging {
                    runtime,
                    published,
                    provisional,
                    refreshing: false,
                };
                // The session moved on while the start was in flight. A
                // provisional start that the session's new id overtook is kept:
                // the next sync renames it.
                let moved_on =
                    !provisional && self.state().id.as_ref() != Some(&active.published.id);
                let had_active = self.messaging.active.is_some();
                if trace_enabled {
                    trace_wake(format_args!(
                        "on_messaging_started ok id={} provisional={provisional} moved_on={moved_on} had_active={had_active} pending={}",
                        active.published.id,
                        active.runtime.pending()
                    ));
                }
                if moved_on || had_active {
                    self.close_messaging(active);
                } else {
                    self.forward_arrivals(active.runtime.clone());
                    self.messaging.set_active(Some(active));
                }
            }
            Err(error) => {
                trace_wake(format_args!(
                    "on_messaging_started err id={} provisional={provisional} error={error}",
                    published.id
                ));
                // One notice per id: a retry that fails again backs off quietly.
                let repeat = self
                    .messaging
                    .failed
                    .as_ref()
                    .filter(|failed| failed.id == published.id);
                let delay = repeat.map_or(self.messaging.first_retry_delay, |failed| {
                    (failed.delay * 2).min(MAX_START_RETRY_DELAY)
                });
                if repeat.is_none() {
                    self.system(format!(
                        "session messaging unavailable: {error} (retrying in the background)"
                    ));
                }
                self.messaging.failed = Some(FailedStart {
                    id: published.id,
                    retry_at: std::time::Instant::now() + delay,
                    delay,
                });
                // An idle loop does not tick: wake it when the retry is due.
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    let _ = tx.send(TurnMsg::MessagingRetry).await;
                });
            }
        }
    }

    pub(crate) fn on_messaging_refreshed(
        &mut self,
        runtime: Arc<hrdr_agent::messaging::Messaging>,
        published: Published,
        provisional: bool,
        result: Result<(), String>,
    ) {
        let Some(active) = self
            .messaging
            .active
            .as_mut()
            .filter(|active| Arc::ptr_eq(&active.runtime, &runtime))
        else {
            return;
        };
        active.refreshing = false;
        // Recorded even on failure, so a value the registry refuses is reported
        // once rather than retried on every frame. A rename the registry refused
        // leaves the registration under its old id, so it stays provisional.
        if result.is_ok() {
            active.provisional = provisional;
        }
        active.published = published;
        if let Err(error) = result {
            self.system(format!(
                "session messaging: updating this session failed: {error}"
            ));
        }
    }

    /// Wake the loop for every arrival: an idle loop does not tick, so without
    /// this a message would wait for the next keypress. Ends once the runtime
    /// closes.
    fn forward_arrivals(&self, runtime: Arc<hrdr_agent::messaging::Messaging>) {
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let trace_enabled = messaging_trace_path().is_some();
            if trace_enabled {
                trace_wake(format_args!(
                    "forward_arrivals spawned open={} pending={}",
                    runtime.is_open(),
                    runtime.pending()
                ));
            }
            while runtime.is_open() {
                runtime.arrival().await;
                if trace_enabled {
                    trace_wake(format_args!(
                        "forward_arrivals arrival open={} pending={}",
                        runtime.is_open(),
                        runtime.pending()
                    ));
                }
                if tx.send(TurnMsg::PeerReady).await.is_err() {
                    if trace_enabled {
                        trace_wake("forward_arrivals channel closed");
                    }
                    return;
                }
                if trace_enabled {
                    trace_wake(format_args!(
                        "forward_arrivals sent PeerReady open={} pending={}",
                        runtime.is_open(),
                        runtime.pending()
                    ));
                }
            }
            if trace_enabled {
                trace_wake(format_args!(
                    "forward_arrivals loop exited open={} pending={}",
                    runtime.is_open(),
                    runtime.pending()
                ));
            }
        });
    }

    /// Close a runtime the session no longer publishes, reporting what it drops.
    fn close_messaging(&self, previous: ActiveMessaging) {
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let undelivered = previous.runtime.close().await;
            if undelivered > 0 {
                let _ = tx
                    .send(TurnMsg::System(format!(
                        "{undelivered} peer message(s) for the previous session were not delivered"
                    )))
                    .await;
            }
        });
    }

    /// Close the runtime as the app exits, counting the messages it drops: those
    /// still in its inbox, and the one already queued behind a turn the quit
    /// cancels.
    pub(crate) async fn shutdown_messaging(&mut self) {
        if let Some(active) = self.messaging.take_active() {
            self.messaging.undelivered_on_exit +=
                active.runtime.close().await + self.registry.pending_peers(hrdr_agent::MAIN_KEY);
        }
    }

    /// Hand the agent the next peer message it can take: wake it when idle, or
    /// queue one behind its current turn when it holds none already.
    pub(crate) fn maybe_deliver_peer(&mut self) {
        let trace_enabled = messaging_trace_path().is_some();
        let pending = if trace_enabled {
            self.messaging
                .active
                .as_ref()
                .map_or(0, |active| active.runtime.pending())
        } else {
            0
        };
        let trace = trace_enabled
            && (std::mem::take(&mut self.messaging.trace_next_delivery) || pending > 0);
        // Once quitting, what is left stays in the inbox for the exit report.
        if self.should_quit {
            if trace {
                trace_wake(format_args!(
                    "maybe_deliver_peer should_quit pending={pending}"
                ));
            }
            return;
        }
        if self.compacting() {
            if trace {
                trace_wake(format_args!(
                    "maybe_deliver_peer compacting pending={pending}"
                ));
            }
            return;
        }
        if self.user_command_running() {
            if trace {
                trace_wake(format_args!(
                    "maybe_deliver_peer user_shell pending={pending}"
                ));
            }
            return;
        }
        let Some(active) = self.messaging.active.as_ref() else {
            if trace {
                trace_wake("maybe_deliver_peer no_active");
            }
            return;
        };
        // A turn whose `Done` is still in flight counts as running: the agent is
        // already marked idle then, but launching here would race that `Done`,
        // which relaunches for anything left on the queue anyway.
        let running = self.running() || self.turn_handle.is_some();
        if running && self.registry.has_pending_peer(hrdr_agent::MAIN_KEY) {
            if trace {
                trace_wake(format_args!(
                    "maybe_deliver_peer busy_with_pending_peer pending={pending} agent_running={} has_turn_handle={}",
                    self.running(),
                    self.turn_handle.is_some()
                ));
            }
            return;
        }
        let Some(steer) = active.runtime.dequeue() else {
            if trace {
                trace_wake(format_args!(
                    "maybe_deliver_peer inbox_empty pending={pending} running={running}"
                ));
            }
            return;
        };
        let remaining = if trace_enabled {
            active.runtime.pending()
        } else {
            0
        };
        if !running {
            // A message can now wake a session nobody has typed into yet. Claim its
            // id before the turn, as a typed first message does, so a sub-agent the
            // turn spawns has its transcript directory.
            self.reserve_session_id(&steer.sent);
        }
        let status = self.registry.enqueue(
            hrdr_agent::MAIN_KEY,
            hrdr_agent::Envelope::from_steer(steer),
        );
        if status != hrdr_agent::messaging::SendStatus::Accepted {
            // The mailbox is bounded: the message was accepted on arrival and has
            // nowhere to go now, so say so rather than drop it in silence.
            self.system("a peer message was not delivered: the agent's queue is full".to_string());
            return;
        }
        if !running {
            if trace_enabled {
                trace_wake(format_args!(
                    "maybe_deliver_peer dequeued -> launch_turn remaining_pending={remaining}"
                ));
            }
            self.launch_turn();
        } else if trace_enabled {
            trace_wake(format_args!(
                "maybe_deliver_peer dequeued -> queued behind running turn remaining_pending={remaining}"
            ));
        }
    }
}

/// The name peers see: the session's own, or its id while it has none yet (a
/// session is named on its first save). The registry refuses an empty field and
/// caps its length, so a long name is cut to fit rather than unpublished.
pub(super) fn published_name(name: &str, id: &str) -> String {
    let name = name.trim();
    let name = if name.is_empty() { id } else { name };
    let max = hrdr_tools::local_ipc::MAX_SESSION_NAME_BYTES;
    let mut end = name.len().min(max);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end].replace('\0', "")
}

#[cfg(test)]
mod tests {
    use super::{published_name, trace_wake_to};

    #[test]
    fn an_unnamed_session_publishes_its_id_and_long_names_fit() {
        assert_eq!(published_name("  ", "session-1"), "session-1");
        assert_eq!(published_name(" release ", "session-1"), "release");
        let max = hrdr_tools::local_ipc::MAX_SESSION_NAME_BYTES;
        let long = "é".repeat(max);
        let published = published_name(&long, "id");
        assert!(published.len() <= max && published.len() > max - 2);
        assert!(published.chars().all(|c| c == 'é'));
    }

    #[test]
    fn wake_trace_writes_timestamped_lines_and_skips_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wake-trace.log");

        trace_wake_to(None, "ignored event");
        assert!(!path.exists());

        trace_wake_to(Some(&path), "sync_messaging start id=new-1");
        trace_wake_to(
            Some(&path),
            format_args!("maybe_deliver_peer pending={}", 1),
        );

        let contents = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 2, "trace contents:\n{contents}");
        let pid_prefix = format!("pid={} +", std::process::id());
        assert!(lines[0].starts_with(&pid_prefix), "line 0: {}", lines[0]);
        assert!(
            lines[0].ends_with("ms sync_messaging start id=new-1"),
            "line 0: {}",
            lines[0]
        );
        assert!(lines[1].starts_with(&pid_prefix), "line 1: {}", lines[1]);
        assert!(
            lines[1].ends_with("ms maybe_deliver_peer pending=1"),
            "line 1: {}",
            lines[1]
        );
    }
}
