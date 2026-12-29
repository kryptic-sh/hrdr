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
use std::time::{Duration, Instant};

use hrdr_agent::messaging::Messaging;
use hrdr_agent::{
    AgentEvent, AgentRegistry, IdleNudgeSnapshot, IdleNudgeTracker, MAIN_KEY, Mailbox,
};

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
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(hrdr_tools::report_owed_to_model)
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

/// Whether this background row is still running and will report by itself when
/// it finishes: a `Running` row of any kind (`Task` included — a sub-agent
/// waiting for a slot or continuing a stretch is not a running registry entry
/// throughout), unless it is a repeating watch (`repeating_command`), which
/// reports for as long as it is allowed to listen rather than once.
fn is_running_reporting_row(t: &hrdr_tools::BackgroundTask) -> bool {
    t.status() == hrdr_tools::BackgroundStatus::Running && t.repeating_command.is_none()
}

fn has_running_reporting_work(
    background_tasks: &std::sync::Mutex<Vec<hrdr_tools::BackgroundTask>>,
) -> bool {
    background_tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .any(is_running_reporting_row)
}

fn format_wait_elapsed(d: Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {}s", secs / 60, secs % 60)
    }
}

/// Wait until the main agent has deliverable work, or no background work that
/// will report by itself remains: no running or queued sub-agent
/// (`has_active_subagent_work`) and no running reporting row
/// (`has_running_reporting_work`). `main_wake` wakes it as soon as a
/// sub-agent message is accepted; a short poll notices work settling without
/// needing a notify per state transition.
///
/// While the wait is open, `idle` advances against `snapshot()` under
/// `timeout_secs`; when the interval elapses the nudge note is submitted onto
/// the main queue (which the caller runs as the next turn) and `Some(notice)`
/// says so — the wait's first deliverable work. The tracker's state lives only
/// inside this wait: the caller resets it after every turn, so each wait arms
/// from scratch.
///
/// Every `heartbeat` interval while the wait stays open, `on_heartbeat`
/// receives a progress line naming the elapsed wait and the active work; a zero
/// `heartbeat` disables it. No registry lock is held while calling
/// `on_heartbeat`.
#[expect(
    clippy::too_many_arguments,
    reason = "headless wait loop takes the mailbox, registry, tasks, wake, idle-nudge inputs, and heartbeat hook directly"
)]
pub(crate) async fn wait_for_main_work(
    mailbox: &Mailbox,
    registry: &AgentRegistry,
    background_tasks: &std::sync::Mutex<Vec<hrdr_tools::BackgroundTask>>,
    main_wake: &tokio::sync::Notify,
    snapshot: impl Fn() -> Option<IdleNudgeSnapshot>,
    idle: &mut IdleNudgeTracker,
    timeout_secs: Option<u64>,
    heartbeat: Duration,
    mut on_heartbeat: impl FnMut(&str),
) -> Option<String> {
    const POLL_INTERVAL: Duration = Duration::from_millis(25);
    let wait_started = Instant::now();
    let mut next_heartbeat = wait_started + heartbeat;
    loop {
        if main_has_deliverable_work(mailbox, background_tasks)
            || (!has_active_subagent_work(registry)
                && !has_running_reporting_work(background_tasks))
        {
            idle.reset();
            return None;
        }
        let notified = main_wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if main_has_deliverable_work(mailbox, background_tasks)
            || (!has_active_subagent_work(registry)
                && !has_running_reporting_work(background_tasks))
        {
            idle.reset();
            return None;
        }
        let poll = idle.poll(Instant::now(), timeout_secs, snapshot());
        if let Some(text) = poll.nudge {
            match registry.input_queue(MAIN_KEY).submit_note(text) {
                Ok(_) => {
                    return Some(hrdr_agent::IDLE_NUDGE_NOTICE.to_string());
                }
                Err(_) => {
                    // Queue full or unavailable: nothing was queued, and the
                    // timer's post-fire reset still spaces the next attempt.
                }
            }
        }
        let now = Instant::now();
        if !heartbeat.is_zero() && now >= next_heartbeat {
            let subs = registry.running_subagents();
            let running_work = running_background_work_labels(background_tasks);
            on_heartbeat(&format_heartbeat_line(
                wait_started.elapsed(),
                &subs,
                &running_work,
            ));
            next_heartbeat = now + heartbeat;
        }
        let poll_left = poll.deadline.map_or(POLL_INTERVAL, |deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .min(POLL_INTERVAL)
        });
        let heartbeat_left = if heartbeat.is_zero() {
            POLL_INTERVAL
        } else {
            next_heartbeat
                .saturating_duration_since(Instant::now())
                .min(POLL_INTERVAL)
        };
        tokio::select! {
            _ = &mut notified => {}
            _ = tokio::time::sleep(poll_left.min(heartbeat_left)) => {}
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

    pub(crate) fn drain_notices(&mut self) -> Vec<hrdr_agent::StampedEvent> {
        let Some((events, next)) = self.registry.timed_events_since(MAIN_KEY, self.cursor) else {
            return Vec::new();
        };
        self.cursor = next;
        self.registry.compact(MAIN_KEY, next);
        events
            .into_iter()
            .map(|(event, _)| event)
            .filter(|event| {
                matches!(
                    event.event(),
                    AgentEvent::PeerRelayed { .. } | AgentEvent::PeerDelivered { .. }
                )
            })
            .collect()
    }
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn row_kind_label(kind: hrdr_tools::BackgroundKind) -> &'static str {
    match kind {
        hrdr_tools::BackgroundKind::Task => "sub-agent",
        hrdr_tools::BackgroundKind::Command => "command",
        hrdr_tools::BackgroundKind::Tool => "tool call",
        hrdr_tools::BackgroundKind::WatchRun { .. } => "watch run",
    }
}

/// Labels of the running reporting rows in insertion order as
/// `(task_row_id, text)`, where `text` is `<kind> #<id> <label>` (without a
/// trailing space when `label` is blank) and `task_row_id` is `Some(id)` for a
/// `Task` row and `None` otherwise.
fn running_background_work_labels(
    background_tasks: &std::sync::Mutex<Vec<hrdr_tools::BackgroundTask>>,
) -> Vec<(Option<u64>, String)> {
    let tasks = background_tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    tasks
        .iter()
        .filter(|t| is_running_reporting_row(t))
        .map(|t| {
            let id = t.id;
            let label = collapse_ws(&t.label);
            let what = row_kind_label(t.kind);
            let text = if label.is_empty() {
                format!("{what} #{id}")
            } else {
                format!("{what} #{id} {label}")
            };
            let task_row_id = (t.kind == hrdr_tools::BackgroundKind::Task).then_some(id);
            (task_row_id, text)
        })
        .collect()
}

/// One progress line for a headless wait: elapsed time, then each active
/// sub-agent (`sub-agent #<bg_id> <label>`) and each entry from
/// [`running_background_work_labels`] whose `Task` row id `subagents` does not
/// already name; `background work` if nothing is left to name.
fn format_heartbeat_line(
    elapsed: Duration,
    subagents: &[(u64, u64, String)],
    running_work: &[(Option<u64>, String)],
) -> String {
    let mut entries = Vec::new();
    for (_, bg_id, label) in subagents {
        let label = collapse_ws(label);
        entries.push(if label.is_empty() {
            format!("sub-agent #{bg_id}")
        } else {
            format!("sub-agent #{bg_id} {label}")
        });
    }
    for (task_row_id, label) in running_work {
        if task_row_id.is_some_and(|id| subagents.iter().any(|(_, bg_id, _)| *bg_id == id)) {
            continue;
        }
        entries.push(label.clone());
    }
    let body = if entries.is_empty() {
        "background work".to_string()
    } else {
        entries.join(", ")
    };
    format!("waiting {} — {body}", format_wait_elapsed(elapsed))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::{
        format_heartbeat_line, has_active_subagent_work, has_running_reporting_work,
        main_has_deliverable_work, running_background_work_labels, wait_for_main_work,
    };
    use hrdr_agent::{AgentEntry, AgentRegistry, IdleNudgeTracker, MAIN_KEY, Mailbox, Origin};
    use hrdr_tools::SandboxMode;

    fn todo(id: u64, status: &str) -> hrdr_tools::TodoItem {
        hrdr_tools::TodoItem {
            id,
            content: format!("todo {id}"),
            status: status.to_string(),
            evidence: None,
            waits_on: None,
        }
    }

    /// A registry entry the tests can build without an `Agent`: a headless
    /// main row (`bg_id` none) or a running sub-agent, with the shared
    /// TODO/goal/background handles a snapshot reads.
    fn entry(key: u64, bg_id: Option<u64>, label: &str, running: bool) -> AgentEntry {
        AgentEntry {
            key,
            bg_id,
            tool_id: None,
            label: label.to_string(),
            model: String::new(),
            provider: None,
            base_url: String::new(),
            effort: None,
            auto_compact: true,
            compaction_reserved: 0,
            auto_compact_at: None,
            sandbox: SandboxMode::None,
            todos: Default::default(),
            goal: Default::default(),
            background_tasks: Default::default(),
            usage: Default::default(),
            events: Default::default(),
            stamp: std::sync::Arc::new(hrdr_agent::StampSource::new()),
            reasoning_open: false,
            pending_notices: Vec::new(),
            turn: Default::default(),
            agent: None,
            mailbox: Mailbox::new(),
            running,
            compacting: false,
            done: false,
            delivered: false,
            pinned: false,
            transcript: None,
            transcript_dir: None,
            transcript_stem: None,
            restored: None,
            retention: Default::default(),
            peer_access: false,
        }
    }

    type State = (
        Arc<std::sync::Mutex<Vec<hrdr_tools::TodoItem>>>,
        Arc<std::sync::Mutex<Option<hrdr_tools::Goal>>>,
        Arc<std::sync::Mutex<Vec<hrdr_tools::BackgroundTask>>>,
    );

    fn state() -> State {
        (
            Arc::new(std::sync::Mutex::new(vec![todo(1, "pending")])),
            Arc::new(std::sync::Mutex::new(None)),
            Arc::new(std::sync::Mutex::new(Vec::new())),
        )
    }

    #[tokio::test]
    async fn an_elapsed_idle_wait_submits_the_nudge_and_says_so() {
        let registry = AgentRegistry::new();
        let main = entry(MAIN_KEY, None, "main", false);
        let mailbox = Arc::clone(&main.mailbox);
        registry.register(main);
        let sub = entry(11, Some(7), "worker", true);
        registry.register(sub);

        let (todos, goal, tasks) = state();
        registry.update(MAIN_KEY, |entry| {
            entry.todos = Arc::clone(&todos);
            entry.goal = Arc::clone(&goal);
            entry.background_tasks = Arc::clone(&tasks);
        });

        let background_tasks = std::sync::Mutex::new(Vec::<hrdr_tools::BackgroundTask>::new());
        let snapshot =
            || hrdr_agent::IdleNudgeSnapshot::from_state(&todos, &goal, &tasks, &registry);
        let mut idle = IdleNudgeTracker::default();
        let wait = tokio::time::timeout(
            Duration::from_secs(2),
            wait_for_main_work(
                &mailbox,
                &registry,
                &background_tasks,
                &tokio::sync::Notify::new(),
                snapshot,
                &mut idle,
                Some(1),
                Duration::ZERO,
                |_| {},
            ),
        )
        .await
        .expect("the idle wait fires within the test timeout");
        assert_eq!(wait, Some(hrdr_agent::IDLE_NUDGE_NOTICE.to_string()));

        // The note reached the main queue as a harness nudge (`Origin::System`)
        // naming the running sub-agent, which makes it deliverable: the run
        // loop's next `agent.run` drains it as the opener.
        let queued = mailbox.drain_all();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].from, Origin::System);
        assert!(
            queued[0].body.sent.contains("sub-agent #7: worker"),
            "{}",
            queued[0].body.sent
        );
        assert!(has_active_subagent_work(&registry), "work still running");
    }

    #[tokio::test]
    async fn no_running_subagent_work_returns_none_promptly() {
        let registry = AgentRegistry::new();
        let main = entry(MAIN_KEY, None, "main", false);
        let mailbox = Arc::clone(&main.mailbox);
        registry.register(main);

        let (todos, goal, tasks) = state();
        registry.update(MAIN_KEY, |entry| {
            entry.todos = Arc::clone(&todos);
            entry.goal = Arc::clone(&goal);
            entry.background_tasks = Arc::clone(&tasks);
        });

        let background_tasks = std::sync::Mutex::new(Vec::<hrdr_tools::BackgroundTask>::new());
        let snapshot =
            || hrdr_agent::IdleNudgeSnapshot::from_state(&todos, &goal, &tasks, &registry);
        let mut idle = IdleNudgeTracker::default();
        let started = std::time::Instant::now();
        let wait = tokio::time::timeout(
            Duration::from_secs(2),
            wait_for_main_work(
                &mailbox,
                &registry,
                &background_tasks,
                &tokio::sync::Notify::new(),
                snapshot,
                &mut idle,
                Some(1),
                Duration::ZERO,
                |_| {},
            ),
        )
        .await
        .expect("no work returns before the test timeout");
        assert_eq!(wait, None);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "returned before the timeout could matter: {:?}",
            started.elapsed()
        );
        assert!(
            !main_has_deliverable_work(&mailbox, &background_tasks),
            "nothing was queued without running work"
        );
    }

    #[tokio::test]
    async fn a_long_subagent_wait_emits_periodic_heartbeats() {
        let registry = AgentRegistry::new();
        let main = entry(MAIN_KEY, None, "main", false);
        let mailbox = Arc::clone(&main.mailbox);
        registry.register(main);
        registry.register(entry(11, Some(7), "worker", true));

        let background_tasks = std::sync::Mutex::new(Vec::<hrdr_tools::BackgroundTask>::new());
        let mut idle = IdleNudgeTracker::default();
        let mut beats = Vec::new();
        let result = tokio::time::timeout(
            Duration::from_millis(300),
            wait_for_main_work(
                &mailbox,
                &registry,
                &background_tasks,
                &tokio::sync::Notify::new(),
                || None,
                &mut idle,
                None,
                Duration::from_millis(15),
                |line| beats.push(line.to_string()),
            ),
        )
        .await;
        assert!(result.is_err(), "running sub-agent keeps the wait open");
        assert!(
            beats.len() >= 2,
            "expected periodic beats, got {}: {beats:?}",
            beats.len()
        );
        for beat in &beats {
            assert!(beat.contains("waiting"), "beat names the wait: {beat}");
            assert!(beat.contains("sub-agent #7"), "beat names bg_id: {beat}");
            assert!(beat.contains("worker"), "beat names the label: {beat}");
            let rest = beat.strip_prefix("waiting ").unwrap_or(beat);
            let (elapsed, _) = rest.split_once(" — ").unwrap_or((rest, ""));
            assert!(elapsed.ends_with('s'), "elapsed ends in seconds: {beat}");
            let elapsed = elapsed.strip_suffix('s').unwrap_or("");
            let is_digits =
                |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
            assert!(
                is_digits(elapsed)
                    || elapsed
                        .split_once("m ")
                        .is_some_and(|(mins, secs)| is_digits(mins) && is_digits(secs)),
                "elapsed is a duration: {beat}"
            );
        }
    }

    #[test]
    fn format_heartbeat_line_formats_elapsed_and_agents() {
        assert_eq!(
            format_heartbeat_line(Duration::from_secs(45), &[(3, 7, " coder ".into())], &[]),
            "waiting 45s — sub-agent #7 coder"
        );
        assert_eq!(
            format_heartbeat_line(
                Duration::from_secs(90),
                &[(3, 7, "coder".into()), (4, 8, "reviewer".into())],
                &[]
            ),
            "waiting 1m 30s — sub-agent #7 coder, sub-agent #8 reviewer"
        );
        assert_eq!(
            format_heartbeat_line(Duration::from_secs(90), &[], &[]),
            "waiting 1m 30s — background work"
        );
        assert_eq!(
            format_heartbeat_line(Duration::from_secs(5), &[(3, 7, "  \t ".into())], &[]),
            "waiting 5s — sub-agent #7"
        );
        let multiline = format_heartbeat_line(
            Duration::from_secs(45),
            &[(3, 7, "coder\nforged\tline".into())],
            &[],
        );
        assert_eq!(multiline, "waiting 45s — sub-agent #7 coder forged line");
        assert!(!multiline.contains(['\n', '\r', '\t']));
        assert_eq!(
            format_heartbeat_line(
                Duration::from_secs(12),
                &[],
                &[(None, "command #42 shell: cargo test".into())]
            ),
            "waiting 12s — command #42 shell: cargo test"
        );
        assert_eq!(
            format_heartbeat_line(
                Duration::from_secs(12),
                &[(3, 7, "coder".into())],
                &[
                    (Some(7), "sub-agent #7 coder".into()),
                    (None, "command #42 shell: cargo test".into())
                ]
            ),
            "waiting 12s — sub-agent #7 coder, command #42 shell: cargo test"
        );
        assert_eq!(
            format_heartbeat_line(
                Duration::from_secs(7),
                &[],
                &[(None, "tool call #43 fetch".into())]
            ),
            "waiting 7s — tool call #43 fetch"
        );
    }

    fn bg_task(
        id: u64,
        kind: hrdr_tools::BackgroundKind,
        done: bool,
        cancelled: bool,
        delivered: bool,
        result: Option<&str>,
    ) -> hrdr_tools::BackgroundTask {
        hrdr_tools::BackgroundTask {
            id,
            kind,
            tool_id: None,
            label: format!("task {id}"),
            log: String::new(),
            done,
            result: result.map(str::to_owned),
            delivered,
            cancelled,
            finished_at: done.then(std::time::SystemTime::now),
            command_type: Default::default(),
            repeating_command: None,
            cancel_notify: None,
            started_at: (!done).then(std::time::Instant::now),
            on_removed: None,
            user_command: None,
            passed: false,
        }
    }

    #[tokio::test]
    async fn wait_returns_when_running_background_command_finishes() {
        let registry = AgentRegistry::new();
        let main = entry(MAIN_KEY, None, "main", false);
        let mailbox = Arc::clone(&main.mailbox);
        registry.register(main);
        let wake = tokio::sync::Notify::new();

        let background_tasks = std::sync::Mutex::new(vec![bg_task(
            10,
            hrdr_tools::BackgroundKind::Command,
            false,
            false,
            false,
            None,
        )]);
        let mut idle = IdleNudgeTracker::default();
        let mut wait = std::pin::pin!(wait_for_main_work(
            &mailbox,
            &registry,
            &background_tasks,
            &wake,
            || None,
            &mut idle,
            None,
            Duration::from_millis(20),
            |_| {},
        ));
        let pending_first = tokio::time::timeout(
            Duration::from_secs(2),
            std::future::poll_fn(|cx| {
                std::task::Poll::Ready(std::future::Future::poll(wait.as_mut(), cx).is_pending())
            }),
        )
        .await
        .expect("the first poll completes");
        assert!(pending_first, "a running command keeps the wait open");

        {
            let mut tasks = background_tasks.lock().unwrap();
            tasks[0].done = true;
            tasks[0].finished_at = Some(std::time::SystemTime::now());
            tasks[0].result = Some("command output".into());
        }
        let notice = tokio::time::timeout(Duration::from_secs(2), wait)
            .await
            .expect("the wait returns once the command's report is owed");
        assert!(
            notice.is_none(),
            "the owed report is deliverable work, not a nudge: {notice:?}"
        );
        assert!(
            main_has_deliverable_work(&mailbox, &background_tasks),
            "the finished command report is owed to the main agent"
        );
    }

    #[test]
    fn running_reporting_work_counts_running_non_repeating_rows_of_every_kind() {
        for kind in [
            hrdr_tools::BackgroundKind::Task,
            hrdr_tools::BackgroundKind::Command,
            hrdr_tools::BackgroundKind::Tool,
            hrdr_tools::BackgroundKind::WatchRun { watch: 99 },
        ] {
            let running = std::sync::Mutex::new(vec![bg_task(1, kind, false, false, false, None)]);
            assert!(has_running_reporting_work(&running), "{kind:?} running");

            let done =
                std::sync::Mutex::new(vec![bg_task(1, kind, true, false, false, Some("ok"))]);
            assert!(!has_running_reporting_work(&done), "{kind:?} done");

            let cancelled = std::sync::Mutex::new(vec![bg_task(1, kind, false, true, false, None)]);
            assert!(
                !has_running_reporting_work(&cancelled),
                "{kind:?} cancelled"
            );
        }

        let mut watch = bg_task(
            2,
            hrdr_tools::BackgroundKind::Command,
            false,
            false,
            false,
            None,
        );
        watch.repeating_command = Some("watch-event".into());
        let repeating = std::sync::Mutex::new(vec![watch]);
        assert!(
            !has_running_reporting_work(&repeating),
            "a repeating watch reports for ever, so it does not keep the wait open"
        );
        assert!(running_background_work_labels(&repeating).is_empty());
    }

    #[tokio::test]
    async fn a_waiting_task_row_alone_keeps_the_wait_open() {
        let registry = AgentRegistry::new();
        let main = entry(MAIN_KEY, None, "main", false);
        let mailbox = Arc::clone(&main.mailbox);
        registry.register(main);

        let background_tasks = std::sync::Mutex::new(vec![bg_task(
            21,
            hrdr_tools::BackgroundKind::Task,
            false,
            false,
            false,
            None,
        )]);
        assert!(!has_active_subagent_work(&registry));

        let wake = tokio::sync::Notify::new();
        let mut idle = IdleNudgeTracker::default();
        let mut wait = std::pin::pin!(wait_for_main_work(
            &mailbox,
            &registry,
            &background_tasks,
            &wake,
            || None,
            &mut idle,
            None,
            Duration::from_millis(5),
            |_| {},
        ));
        let stayed_open = tokio::time::timeout(Duration::from_millis(100), &mut wait)
            .await
            .is_err();
        assert!(
            stayed_open,
            "a Running Task row alone keeps the wait open without an active registry entry"
        );

        {
            let mut tasks = background_tasks.lock().unwrap();
            tasks[0].done = true;
            tasks[0].result = Some("finished report".into());
        }
        let notice = tokio::time::timeout(Duration::from_secs(2), wait)
            .await
            .expect("the wait ends once the Task row's report is owed");
        assert_eq!(notice, None);
        assert!(main_has_deliverable_work(&mailbox, &background_tasks));
    }

    #[test]
    fn poisoned_background_task_locks_recover_instead_of_reporting_no_work() {
        let background_tasks = std::sync::Mutex::new(vec![bg_task(
            30,
            hrdr_tools::BackgroundKind::Command,
            false,
            false,
            false,
            None,
        )]);
        let poison = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = background_tasks.lock().unwrap();
            panic!("poison the lock");
        }));
        assert!(poison.is_err());

        assert!(has_running_reporting_work(&background_tasks));
        assert_eq!(
            running_background_work_labels(&background_tasks),
            vec![(None, "command #30 task 30".to_string())]
        );

        background_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(bg_task(
                31,
                hrdr_tools::BackgroundKind::Tool,
                true,
                false,
                false,
                Some("finished"),
            ));
        let registry = AgentRegistry::new();
        let main = entry(MAIN_KEY, None, "main", false);
        let mailbox = Arc::clone(&main.mailbox);
        registry.register(main);
        assert!(main_has_deliverable_work(&mailbox, &background_tasks));
    }

    #[test]
    fn running_background_work_labels_name_running_reporting_rows_only() {
        let mut cmd = bg_task(
            11,
            hrdr_tools::BackgroundKind::Command,
            false,
            false,
            false,
            None,
        );
        cmd.label = "  cargo \n\t test  ".into();
        let mut tool = bg_task(
            12,
            hrdr_tools::BackgroundKind::Tool,
            false,
            false,
            false,
            None,
        );
        tool.label = "  \t ".into();
        let mut done_cmd = bg_task(
            13,
            hrdr_tools::BackgroundKind::Command,
            true,
            false,
            true,
            Some("done"),
        );
        done_cmd.label = "finished".into();
        let cancelled_tool = bg_task(
            14,
            hrdr_tools::BackgroundKind::Tool,
            false,
            true,
            false,
            None,
        );
        let subagent = bg_task(
            15,
            hrdr_tools::BackgroundKind::Task,
            false,
            false,
            false,
            None,
        );
        let mut watch = bg_task(
            16,
            hrdr_tools::BackgroundKind::Command,
            false,
            false,
            false,
            None,
        );
        watch.repeating_command = Some("watch-event".into());
        let tasks =
            std::sync::Mutex::new(vec![cmd, tool, done_cmd, cancelled_tool, subagent, watch]);
        assert_eq!(
            running_background_work_labels(&tasks),
            vec![
                (None, "command #11 cargo test".to_string()),
                (None, "tool call #12".to_string()),
                (Some(15), "sub-agent #15 task 15".to_string()),
            ]
        );
        assert!(has_running_reporting_work(&tasks));
    }

    #[tokio::test]
    async fn a_full_queue_refusing_a_nudge_keeps_waiting_on_the_command() {
        use hrdr_agent::messaging::SendStatus;

        let registry = AgentRegistry::new();
        let main = entry(MAIN_KEY, None, "main", false);
        let mailbox = Arc::clone(&main.mailbox);
        registry.register(main);

        // A held `/compact` routes `submit_note` (via `send_in_order`) into the
        // mailbox's `held` queue, which is not `is_empty()`. Filling `held` to
        // MAX_INBOX_MESSAGES makes `submit_note` fail with `QueueFull` while
        // `main_has_deliverable_work` is still false.
        assert_eq!(
            registry
                .input_queue(MAIN_KEY)
                .queue_command(hrdr_agent::QueuedCommand::Compact {
                    agent: MAIN_KEY,
                    instructions: None,
                },),
            Ok(())
        );
        for i in 0..hrdr_agent::messaging::MAX_INBOX_MESSAGES {
            assert_eq!(
                mailbox.send_in_order(hrdr_agent::Envelope::system(format!("fill {i}"))),
                SendStatus::Accepted
            );
        }
        assert!(mailbox.is_empty());
        assert!(matches!(
            registry.input_queue(MAIN_KEY).submit_note("one more"),
            Err(hrdr_agent::InputRefused::QueueFull)
        ));

        let (todos, goal, entry_tasks) = state();
        entry_tasks.lock().unwrap().push(bg_task(
            10,
            hrdr_tools::BackgroundKind::Command,
            false,
            false,
            false,
            None,
        ));
        assert!(!main_has_deliverable_work(&mailbox, &entry_tasks));

        let snapshot =
            || hrdr_agent::IdleNudgeSnapshot::from_state(&todos, &goal, &entry_tasks, &registry);
        let mut idle = IdleNudgeTracker::default();
        idle.poll(
            std::time::Instant::now() - Duration::from_secs(10),
            Some(1),
            snapshot(),
        );
        let wake = tokio::sync::Notify::new();
        let mut wait = std::pin::pin!(wait_for_main_work(
            &mailbox,
            &registry,
            &entry_tasks,
            &wake,
            snapshot,
            &mut idle,
            Some(1),
            Duration::ZERO,
            |_| {},
        ));
        let stayed_open = tokio::time::timeout(
            Duration::from_secs(2),
            std::future::poll_fn(|cx| {
                std::task::Poll::Ready(std::future::Future::poll(wait.as_mut(), cx).is_pending())
            }),
        )
        .await
        .expect("first poll completes");
        assert!(
            stayed_open,
            "a QueueFull refusal keeps waiting on the command"
        );
        assert!(
            mailbox.is_empty(),
            "nothing was queued onto the message queue"
        );
    }
}
