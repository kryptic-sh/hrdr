//! The host-owned wait for background work: the `Waiting { on }` status, the
//! idle nudge, and the opener-less turn that delivers an owed report.

use std::sync::{
    Arc,
    Mutex,
    PoisonError,
    Weak,
};
use std::time::{
    Duration,
    Instant,
};

use super::AgentRef;
use super::host::{
    HostState,
    RunningTurn,
    SessionHost,
};
use super::types::SessionStatus;
use crate::{
    AgentRegistry,
    MAIN_KEY,
    Mailbox,
};

/// How often the wait re-checks background work and the session state. A
/// background row settling and a sub-agent finishing do not all signal the
/// same wake, so a short poll backs up [`AgentRegistry::main_wake`].
const POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Claim the wait slot and publish the initial status synchronously: returns
/// whether a wait task should be spawned. Runs under the host state lock so the
/// caller can push the `TurnEnded` event in the same critical section and a
/// client's snapshot after it never sees a stale `Idle`.
pub(super) fn prepare_locked(host: &SessionHost, state: &mut HostState) -> bool {
    if state.closed || state.turns.contains_key(&AgentRef::Main) || state.wait_task {
        return false;
    }
    state.wait_task = true;
    let (report_owed, running_tasks) = background_wait_state(host);
    let has_deliverable = mailbox_has_deliverable(&host.mailbox) || report_owed;
    let has_work = has_active_subagent_work(&host.registry) || running_tasks;
    if !has_deliverable && !has_work {
        state.wait_task = false;
        return false;
    }
    let labels = if has_work {
        active_work_labels(
            &host.registry,
            main_background_tasks(&host.registry).as_deref(),
        )
    } else {
        Vec::new()
    };
    let waiting = SessionStatus::Waiting { on: labels };
    if state.status != waiting {
        state.status = waiting;
        state.updated_at_ms = crate::transcript::now_ms();
    }
    true
}

/// Claim the wait slot and publish the initial status synchronously: returns
/// whether a wait task should be spawned.
#[cfg(test)]
pub(super) fn prepare(host: &Arc<SessionHost>) -> bool {
    let mut state = host.state.lock().unwrap_or_else(PoisonError::into_inner);
    prepare_locked(host, &mut state)
}

/// Spawn the wait task prepared by [`prepare_locked`].
pub(super) fn spawn(host: &Arc<SessionHost>) {
    let weak = Arc::downgrade(host);
    tokio::spawn(run(weak));
}

#[cfg(test)]
pub(super) fn start(host: &Arc<SessionHost>) {
    if prepare(host) {
        spawn(host);
    }
}

/// Whether the main mailbox holds an envelope a turn would actually drain.
fn mailbox_has_deliverable(mailbox: &Mailbox) -> bool {
    !mailbox.is_empty()
        && mailbox
            .snapshot()
            .iter()
            .any(|envelope| !envelope.is_peer_control())
}

fn main_background_tasks(
    registry: &AgentRegistry,
) -> Option<Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>>> {
    registry.with(|entries| {
        entries
            .iter()
            .find(|entry| entry.key == MAIN_KEY)
            .map(|entry| Arc::clone(&entry.background_tasks))
    })
}

/// The background rows' deliverable and still-running state, read under one
/// lock: a row finishing between two separate checks could otherwise hide the
/// report it just published and let the wait end with it still owed.
fn background_wait_state(host: &SessionHost) -> (bool, bool) {
    main_background_tasks(&host.registry).map_or((false, false), |tasks| {
        let tasks = tasks.lock().unwrap_or_else(PoisonError::into_inner);
        (
            tasks.iter().any(hrdr_tools::report_owed_to_model),
            tasks.iter().any(is_running_reporting_row),
        )
    })
}

fn main_report_owed(registry: &AgentRegistry) -> bool {
    main_background_tasks(registry).is_some_and(|tasks| {
        tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(hrdr_tools::report_owed_to_model)
    })
}

/// Whether any background sub-agent still has work that can produce a report
/// or message for the main agent.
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

/// Whether a background row is still running and will report by itself when
/// it finishes: a running row that is not a repeating watch, which reports for
/// as long as it is allowed to listen rather than once.
fn is_running_reporting_row(task: &hrdr_tools::BackgroundTask) -> bool {
    task.status() == hrdr_tools::BackgroundStatus::Running && task.repeating_command.is_none()
}

fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn row_kind_label(kind: hrdr_tools::BackgroundKind) -> &'static str {
    match kind {
        hrdr_tools::BackgroundKind::Task => "sub-agent",
        hrdr_tools::BackgroundKind::Command => "command",
        hrdr_tools::BackgroundKind::Tool => "tool call",
        hrdr_tools::BackgroundKind::WatchRun { .. } => "watch run",
    }
}

fn active_work_labels(
    registry: &AgentRegistry,
    tasks: Option<&Mutex<Vec<hrdr_tools::BackgroundTask>>>,
) -> Vec<String> {
    let mut labels = Vec::new();
    let mut task_ids = Vec::new();
    if let Some(tasks) = tasks {
        let tasks = tasks.lock().unwrap_or_else(PoisonError::into_inner);
        for task in tasks.iter().filter(|task| is_running_reporting_row(task)) {
            let label = collapse_ws(&task.label);
            let what = row_kind_label(task.kind);
            let text = if label.is_empty() {
                format!("{what} #{}", task.id)
            } else {
                format!("{what} #{} {label}", task.id)
            };
            if task.kind == hrdr_tools::BackgroundKind::Task {
                task_ids.push(task.id);
            }
            labels.push(text);
        }
    }
    for (_, bg_id, label) in registry.running_subagents() {
        if task_ids.contains(&bg_id) {
            continue;
        }
        let label = collapse_ws(&label);
        labels.push(if label.is_empty() {
            format!("sub-agent #{bg_id}")
        } else {
            format!("sub-agent #{bg_id} {label}")
        });
    }
    labels
}

async fn run(weak: Weak<SessionHost>) {
    let mut idle = crate::IdleNudgeTracker::default();
    loop {
        let Some(host) = weak.upgrade() else {
            return;
        };
        let wake = host.registry.main_wake();
        let notified = wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        if host.wait_superseded() {
            host.end_wait_task();
            return;
        }
        let (report_owed, running_tasks) = background_wait_state(&host);
        if mailbox_has_deliverable(&host.mailbox) || report_owed {
            idle.reset();
            if start_delivery_turn(&host).await {
                return;
            }
            continue;
        }
        let tasks = main_background_tasks(&host.registry);
        let has_work = has_active_subagent_work(&host.registry) || running_tasks;
        if !has_work {
            host.end_wait_task();
            return;
        }
        let labels = active_work_labels(&host.registry, tasks.as_deref());
        host.set_waiting(labels);

        let snapshot = host.registry.idle_nudge_snapshot(MAIN_KEY);
        let poll = idle.poll(Instant::now(), host.idle_nudge_timeout_secs, snapshot);
        let sleep_for = poll.deadline.map_or(POLL_INTERVAL, |deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .min(POLL_INTERVAL)
        });
        if let Some(text) = poll.nudge {
            match host.registry.input_queue(MAIN_KEY).submit_note(text) {
                Ok(_) => {
                    host.registry.record(
                        MAIN_KEY,
                        crate::AgentEvent::Notice(crate::IDLE_NUDGE_NOTICE.to_string()),
                    );
                    if start_delivery_turn(&host).await {
                        return;
                    }
                }
                Err(_) => {
                    // Queue full or closed, so nothing was queued: reset the
                    // tracker rather than spinning on it every POLL_INTERVAL.
                    idle.reset();
                }
            }
        }
        drop(host);
        tokio::select! {
            _ = &mut notified => {}
            _ = tokio::time::sleep(sleep_for) => {}
        }
    }
}

/// Reserve and launch the main agent's turn for queued input or an owed
/// background report. Clears `wait_task` under the state lock that inserts
/// the turn, so a turn finishing quickly starts its own wait.
async fn start_delivery_turn(host: &Arc<SessionHost>) -> bool {
    let lock = host.turn_lock(&AgentRef::Main);
    let _turn_guard = lock.lock().await;
    let (turn_id, generation) = {
        let mut state = host.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.closed || state.turns.contains_key(&AgentRef::Main) {
            return false;
        }
        let generation = match host.registry.reserve_queued_turn(MAIN_KEY) {
            Some(generation) => generation,
            None => {
                if !main_report_owed(&host.registry) {
                    return false;
                }
                let Some(generation) = host.registry.reserve_idle_turn(MAIN_KEY) else {
                    return false;
                };
                generation
            }
        };
        let turn_id = state.next_turn_id;
        state.next_turn_id = state.next_turn_id.saturating_add(1);
        state.turns.insert(
            AgentRef::Main,
            RunningTurn {
                id: turn_id,
                generation,
                handle: None,
            },
        );
        state.wait_task = false;
        state.status = SessionStatus::Running { turn: turn_id };
        state.updated_at_ms = crate::transcript::now_ms();
        (turn_id, generation)
    };
    let _ = host.arm_turn(AgentRef::Main, MAIN_KEY, generation, turn_id);
    true
}

impl SessionHost {
    /// Release the wait slot and return an idle Waiting status to `Idle`.
    fn end_wait_task(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.wait_task = false;
        let went_idle =
            state.turns.is_empty() && matches!(state.status, SessionStatus::Waiting { .. });
        if went_idle {
            state.status = SessionStatus::Idle;
            state.updated_at_ms = crate::transcript::now_ms();
        }
        drop(state);
        if went_idle {
            self.events.wake();
        }
    }

    fn wait_superseded(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.closed || !state.turns.is_empty()
    }

    fn set_waiting(&self, on: Vec<String>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.closed || !state.turns.is_empty() {
            return;
        }
        let status = SessionStatus::Waiting { on };
        if state.status != status {
            state.status = status;
            state.updated_at_ms = crate::transcript::now_ms();
        }
    }
}
