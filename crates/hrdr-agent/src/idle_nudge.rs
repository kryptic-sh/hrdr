//! Idle-wait timed nudges: the backstop for a main agent that ended its turn to
//! wait on background work and has been sitting idle ever since.
//!
//! Turn-end nudges deliberately stay quiet while background work runs — ending
//! the turn to wait for a background command or sub-agent is the right move.
//! When that background work hangs, though, nothing wakes the session. The
//! idle nudge lives in the frontend drivers (the TUI and headless run), not in
//! `Agent::run`, and fires only while the main agent is idle, background work is
//! still running, and an unfinished TODO or active goal remains.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::{
    Mutex,
    PoisonError,
};
use std::time::{
    Duration,
    Instant,
};

use hrdr_tools::{
    BackgroundKind,
    BackgroundStatus,
    BackgroundTask,
    Goal,
    TodoItem,
    report_owed_to_model,
};

use crate::turn_loop::nudge_due;
use crate::{
    Agent,
    AgentRegistry,
};

/// The system-note text recorded when an idle nudge fires: background work is
/// still running and the agent should check it.
pub const IDLE_NUDGE_NOTICE: &str = "idle nudge sent — background work is still running";

/// One piece of running background work keeping an idle wait open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdleWaitTask {
    /// Background row id (for a sub-agent, its `task#N` background id).
    pub id: u64,
    /// Which producer owns the work.
    pub kind: BackgroundKind,
    /// Display label, or empty for none.
    pub label: String,
}

/// What an idle agent is waiting on and still owes: the inputs that decide
/// whether an idle nudge is armed and reset its timer when they change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdleNudgeSnapshot {
    running: Vec<IdleWaitTask>,
    unfinished_todos: usize,
    active_goal: Option<String>,
}

/// The result of one [`IdleNudgeTracker::poll`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdleNudgePoll {
    /// Nudge text to deliver to the model, when the timer just elapsed.
    pub nudge: Option<String>,
    /// Next instant the driver should poll at (the timer's due instant), or
    /// `None` while disabled or unarmed.
    pub deadline: Option<Instant>,
}

struct Episode {
    snapshot: IdleNudgeSnapshot,
    timeout: Duration,
    since: Instant,
}

/// Tracks one agent's idle-wait episode across polls.
///
/// The timer is armed on the first eligible poll and re-armed from scratch
/// whenever the snapshot or timeout changes, when [`Self::reset`] is called
/// (user input, turn start/end), or after it fires — so repeated nudges for the
/// same stuck work are a full interval apart.
#[derive(Default)]
pub struct IdleNudgeTracker {
    episode: Option<Episode>,
}

impl IdleNudgeTracker {
    /// Clear any running episode and deadline.
    pub fn reset(&mut self) {
        self.episode = None;
    }

    /// Advance the idle timer to `now`.
    ///
    /// `None` or `Some(0)` for `timeout_secs` disables the timer, and `None` for
    /// `snapshot` means the agent is not in an idle-wait state worth nudging;
    /// either clears the episode and returns no deadline.
    pub fn poll(
        &mut self,
        now: Instant,
        timeout_secs: Option<u64>,
        snapshot: Option<IdleNudgeSnapshot>,
    ) -> IdleNudgePoll {
        let Some(timeout_secs) = timeout_secs.filter(|secs| *secs > 0) else {
            self.reset();
            return IdleNudgePoll {
                nudge: None,
                deadline: None,
            };
        };
        let Some(snapshot) = snapshot else {
            self.reset();
            return IdleNudgePoll {
                nudge: None,
                deadline: None,
            };
        };
        let timeout = Duration::from_secs(timeout_secs);
        let unchanged = self
            .episode
            .as_ref()
            .is_some_and(|ep| ep.timeout == timeout && ep.snapshot == snapshot);
        if !unchanged {
            self.episode = Some(Episode {
                snapshot,
                timeout,
                since: now,
            });
            return IdleNudgePoll {
                nudge: None,
                deadline: now.checked_add(timeout),
            };
        }

        match self.episode.as_mut() {
            Some(ep) if nudge_due(ep.since, now, Some(timeout)) => {
                let nudge = ep.snapshot.nudge_text();
                ep.since = now;
                IdleNudgePoll {
                    nudge: Some(nudge),
                    deadline: now.checked_add(timeout),
                }
            }
            Some(ep) => IdleNudgePoll {
                nudge: None,
                deadline: ep.since.checked_add(timeout),
            },
            // Only reachable if `unchanged` lied, which it cannot.
            None => {
                self.episode = Some(Episode {
                    snapshot,
                    timeout,
                    since: now,
                });
                IdleNudgePoll {
                    nudge: None,
                    deadline: now.checked_add(timeout),
                }
            }
        }
    }
}

impl IdleNudgeSnapshot {
    /// Build a snapshot from the agent's live TODO, goal, background-task and
    /// registry state, or `None` when no idle nudge should be armed.
    ///
    /// Every lock is taken and released on its own — never nested — and
    /// `registry.running_subagents()` runs before `background_tasks` is
    /// locked. Eligibility requires:
    /// - no undelivered report owed on any background row (that delivery is
    ///   already a wakeup);
    /// - at least one running background row or running sub-agent. A repeating
    ///   watch does not count: it waits for events for as long as the session is
    ///   open, so running for hours says nothing about being stuck. Nor does the
    ///   user's own `!command`, which is nothing the model waits on;
    /// - at least one unfinished (`!completed && !cancelled`) TODO or an active
    ///   (`Goal::is_active`, not paused) goal.
    pub fn from_state(
        todos: &Mutex<Vec<TodoItem>>,
        goal: &Mutex<Option<Goal>>,
        background_tasks: &Mutex<Vec<BackgroundTask>>,
        registry: &AgentRegistry,
    ) -> Option<Self> {
        let subagents = registry.running_subagents();

        let unfinished_todos = todos
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|t| t.is_unfinished())
            .count();
        let active_goal = goal
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .filter(|g| g.is_active())
            .map(|g| g.content.clone());

        if unfinished_todos == 0 && active_goal.is_none() {
            return None;
        }

        let mut running = Vec::new();
        {
            let tasks = background_tasks
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if tasks.iter().any(report_owed_to_model) {
                return None;
            }
            for task in tasks.iter().filter(|t| {
                t.status() == BackgroundStatus::Running
                    && t.repeat.is_none()
                    && t.user_command.is_none()
            }) {
                running.push(IdleWaitTask {
                    id: task.id,
                    kind: task.kind,
                    label: task.label.clone(),
                });
            }
        }

        // A sub-agent usually has a `BackgroundKind::Task` row with its
        // `bg_id`, but a retained sub-agent with a queued steer has a finished
        // row while still being active work. Represent each `bg_id` once.
        let mut seen_bg_ids: HashSet<u64> = running
            .iter()
            .filter(|t| t.kind == BackgroundKind::Task)
            .map(|t| t.id)
            .collect();
        for (_key, bg_id, label) in subagents {
            if seen_bg_ids.insert(bg_id) {
                running.push(IdleWaitTask {
                    id: bg_id,
                    kind: BackgroundKind::Task,
                    label,
                });
            }
        }

        if running.is_empty() {
            return None;
        }
        running.sort_by_key(|t| t.id);

        Some(Self {
            running,
            unfinished_todos,
            active_goal,
        })
    }

    /// The system note sent to the model when the idle wait times out.
    pub fn nudge_text(&self) -> String {
        let mut text = String::from(
            "[Idle nudge: no turn is running and the idle wait has elapsed while background work \
             is still running. Check on it in case it is stuck:\n",
        );
        for task in &self.running {
            let kind_label = match task.kind {
                BackgroundKind::Command => "background command",
                BackgroundKind::Task => "sub-agent",
                BackgroundKind::Tool => "background tool call",
                BackgroundKind::WatchRun { .. } => "background watch's run",
            };
            let label = task.label.trim();
            if label.is_empty() {
                let _ = writeln!(text, "- {kind_label} #{}: task #{}", task.id, task.id);
            } else {
                let _ = writeln!(text, "- {kind_label} #{}: {label}", task.id);
            }
        }
        text.push_str(
            "If it is still making progress, leave it running and end this turn. If it is stuck, \
             cancel it with `agent_cancel`, or steer the sub-agent with `session_message`, and tell \
             the user what you did",
        );
        if let Some(goal) = &self.active_goal {
            let _ = write!(text, ". Active goal: ○ {goal}");
        }
        if self.unfinished_todos > 0 {
            let _ = write!(text, ". Unfinished TODO items: {}", self.unfinished_todos);
        }
        text.push_str(".]");
        text
    }
}

impl Agent {
    /// This agent's idle-wait snapshot from its own live handles — for drivers
    /// that own an `Agent` directly (headless), where registration does not
    /// attach the agent's TODO/goal/background handles to its registry entry.
    pub fn idle_nudge_snapshot(&self) -> Option<IdleNudgeSnapshot> {
        IdleNudgeSnapshot::from_state(
            &self.ctx.todos,
            &self.ctx.goal,
            &self.ctx.background_tasks,
            &self.registry,
        )
    }
}

impl AgentRegistry {
    /// The idle-wait snapshot for agent `key` without locking its `Agent`
    /// handle — for the TUI event loop, which must never block on the agent.
    ///
    /// Returns `None` when `key` is missing, running, compacting, or has queued
    /// mailbox messages or held commands (each of those already wakes it).
    /// Clones the entry's shared handles under the registry lock, releases that
    /// lock, and only then reads them via [`IdleNudgeSnapshot::from_state`].
    pub fn idle_nudge_snapshot(&self, key: u64) -> Option<IdleNudgeSnapshot> {
        let (todos, goal, background_tasks) = self.with(|entries| {
            let entry = entries.iter().find(|e| e.key == key)?;
            if entry.running
                || entry.compacting
                || !entry.mailbox.is_empty()
                || entry.mailbox.held_commands() > 0
            {
                return None;
            }
            Some((
                std::sync::Arc::clone(&entry.todos),
                std::sync::Arc::clone(&entry.goal),
                std::sync::Arc::clone(&entry.background_tasks),
            ))
        })?;
        IdleNudgeSnapshot::from_state(&todos, &goal, &background_tasks, self)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::registry::tests::entry;
    use hrdr_tools::{
        GoalStatus,
        report_is_owed,
    };
    use tokio::sync::Notify;

    fn todo(id: u64, status: &str) -> TodoItem {
        TodoItem {
            id,
            content: format!("todo {id}"),
            status: status.to_string(),
            evidence: None,
            waits_on: None,
        }
    }

    fn command_task(id: u64, label: &str) -> BackgroundTask {
        BackgroundTask {
            id,
            kind: BackgroundKind::Command,
            label: label.to_string(),
            ..Default::default()
        }
    }

    type TestState = (
        Arc<Mutex<Vec<TodoItem>>>,
        Arc<Mutex<Option<Goal>>>,
        Arc<Mutex<Vec<BackgroundTask>>>,
    );

    fn state(todos: &[TodoItem], goal: Option<Goal>, tasks: &[BackgroundTask]) -> TestState {
        (
            Arc::new(Mutex::new(todos.to_vec())),
            Arc::new(Mutex::new(goal)),
            Arc::new(Mutex::new(tasks.to_vec())),
        )
    }

    /// The user's own `!command` is nothing the model waits on: running, it
    /// arms no nudge, and finished but undelivered it suppresses none.
    #[test]
    fn a_users_command_neither_arms_nor_suppresses_the_nudge() {
        let registry = AgentRegistry::new();
        let running = BackgroundTask {
            user_command: Some("npm run dev".to_string()),
            ..command_task(5, "shell: npm run dev")
        };
        let (todos, goal, tasks) =
            state(&[todo(1, "pending")], None, std::slice::from_ref(&running));
        assert!(IdleNudgeSnapshot::from_state(&todos, &goal, &tasks, &registry).is_none());

        let owed = BackgroundTask {
            done: true,
            result: Some("finished".to_string()),
            ..running
        };
        let (todos, goal, tasks) = state(
            &[todo(1, "pending")],
            None,
            &[command_task(36, "shell: build"), owed],
        );
        assert!(IdleNudgeSnapshot::from_state(&todos, &goal, &tasks, &registry).is_some());
    }

    #[test]
    fn the_idle_nudge_fires_only_with_running_work_and_open_work() {
        let registry = AgentRegistry::new();

        let (todos, goal, tasks) = state(
            &[todo(1, "pending")],
            None,
            &[command_task(36, "shell: build")],
        );
        let snap = IdleNudgeSnapshot::from_state(&todos, &goal, &tasks, &registry);
        assert!(
            snap.is_some(),
            "running command plus pending TODO is eligible"
        );

        let (todos, goal, tasks) = state(
            &[],
            Some(Goal::new("ship it".to_string())),
            &[command_task(36, "shell: build")],
        );
        let snap = IdleNudgeSnapshot::from_state(&todos, &goal, &tasks, &registry);
        assert!(
            snap.is_some(),
            "running command plus active goal is eligible"
        );

        // No running background work at all: never eligible, even with open TODOs.
        let (todos, goal, tasks) = state(&[todo(1, "pending")], None, &[]);
        assert!(IdleNudgeSnapshot::from_state(&todos, &goal, &tasks, &registry).is_none());
        let (todos, goal, tasks) = state(
            &[todo(1, "pending")],
            None,
            &[BackgroundTask {
                done: true,
                result: Some("ok".to_string()),
                delivered: true,
                finished_at: Some(std::time::SystemTime::now()),
                ..command_task(36, "shell: build")
            }],
        );
        assert!(IdleNudgeSnapshot::from_state(&todos, &goal, &tasks, &registry).is_none());

        // Paused goal alone with no unfinished TODO is not open work.
        let paused = Goal {
            content: "paused goal".to_string(),
            status: GoalStatus::Paused,
        };
        let (todos, goal, tasks) = state(&[], Some(paused), &[command_task(36, "shell: build")]);
        assert!(IdleNudgeSnapshot::from_state(&todos, &goal, &tasks, &registry).is_none());

        // An owed report on any row suppresses the nudge: delivery is a wakeup.
        let owed = BackgroundTask {
            done: true,
            result: Some("finished".to_string()),
            delivered: false,
            ..command_task(99, "shell: earlier")
        };
        assert!(report_is_owed(&owed));
        let (todos, goal, tasks) = state(
            &[todo(1, "pending")],
            None,
            &[command_task(36, "shell: build"), owed],
        );
        assert!(IdleNudgeSnapshot::from_state(&todos, &goal, &tasks, &registry).is_none());

        // None and Some(0) timeouts disable the tracker even on eligible state.
        let (todos, goal, tasks) = state(
            &[todo(1, "pending")],
            None,
            &[command_task(36, "shell: build")],
        );
        let snap = IdleNudgeSnapshot::from_state(&todos, &goal, &tasks, &registry);
        let mut tracker = IdleNudgeTracker::default();
        let start = Instant::now();
        for disabled in [None, Some(0)] {
            for after in [0, 3600] {
                let poll = tracker.poll(start + Duration::from_secs(after), disabled, snap.clone());
                assert_eq!(poll.nudge, None);
                assert_eq!(poll.deadline, None);
            }
        }
    }

    /// A mailbox watch listens for hours by design: a nudge would ask the model
    /// every interval whether to cancel what it was told to leave running.
    #[test]
    fn a_listening_repeating_watch_is_never_taken_for_stuck_work() {
        let registry = AgentRegistry::default();
        let watch = BackgroundTask {
            repeat: Some(hrdr_tools::RepeatSpec::Command("listen".to_string())),
            ..command_task(40, "watch: listen")
        };

        let (todos, goal, tasks) = state(
            &[todo(1, "pending")],
            Some(Goal {
                content: "answer the messages".to_string(),
                status: GoalStatus::Pending,
            }),
            std::slice::from_ref(&watch),
        );
        assert_eq!(
            IdleNudgeSnapshot::from_state(&todos, &goal, &tasks, &registry),
            None,
            "a watch alone arms nothing"
        );

        // Beside other work it stays out of the note, so nothing suggests ending it.
        let (todos, goal, tasks) = state(
            &[todo(1, "pending")],
            None,
            &[command_task(36, "shell: build"), watch],
        );
        let text = IdleNudgeSnapshot::from_state(&todos, &goal, &tasks, &registry)
            .expect("the build still arms the nudge")
            .nudge_text();
        assert!(text.contains("#36") && !text.contains("#40"), "{text}");
    }

    #[test]
    fn the_idle_timer_resets_when_the_waiting_state_changes() {
        let start = Instant::now();
        let mut tracker = IdleNudgeTracker::default();
        let snap_a = IdleNudgeSnapshot {
            running: vec![IdleWaitTask {
                id: 36,
                kind: BackgroundKind::Command,
                label: "shell: a".to_string(),
            }],
            unfinished_todos: 1,
            active_goal: None,
        };
        let snap_b = IdleNudgeSnapshot {
            running: vec![IdleWaitTask {
                id: 37,
                kind: BackgroundKind::Command,
                label: "shell: b".to_string(),
            }],
            unfinished_todos: 1,
            active_goal: None,
        };

        // First poll seeds without firing.
        let first = tracker.poll(start, Some(60), Some(snap_a.clone()));
        assert_eq!(first.nudge, None);
        assert_eq!(first.deadline, start.checked_add(Duration::from_secs(60)));

        // Before timeout: no nudge, same deadline.
        let midway = tracker.poll(
            start + Duration::from_secs(30),
            Some(60),
            Some(snap_a.clone()),
        );
        assert_eq!(midway.nudge, None);
        assert_eq!(midway.deadline, start.checked_add(Duration::from_secs(60)));

        // Changed running set resets the clock.
        let changed_at = start + Duration::from_secs(50);
        let reseeded = tracker.poll(changed_at, Some(60), Some(snap_b.clone()));
        assert_eq!(reseeded.nudge, None);
        assert_eq!(
            reseeded.deadline,
            changed_at.checked_add(Duration::from_secs(60))
        );
        // Old deadline passes without firing because state changed.
        let old_due = tracker.poll(
            start + Duration::from_secs(65),
            Some(60),
            Some(snap_b.clone()),
        );
        assert_eq!(old_due.nudge, None);

        // Changed timeout also resets the clock.
        let timeout_changed_at = start + Duration::from_secs(70);
        let re_timeout = tracker.poll(timeout_changed_at, Some(100), Some(snap_b.clone()));
        assert_eq!(
            re_timeout.deadline,
            timeout_changed_at.checked_add(Duration::from_secs(100))
        );
        assert_eq!(re_timeout.nudge, None);

        // At/after timeout it fires once and schedules a fresh full interval.
        let due_at = timeout_changed_at + Duration::from_secs(100);
        let fired = tracker.poll(due_at, Some(100), Some(snap_b.clone()));
        assert!(fired.nudge.is_some());
        assert_eq!(fired.deadline, due_at.checked_add(Duration::from_secs(100)));
        let immediate_repoll = tracker.poll(
            due_at + Duration::from_secs(1),
            Some(100),
            Some(snap_b.clone()),
        );
        assert_eq!(immediate_repoll.nudge, None, "no immediate double-fire");
        assert_eq!(
            immediate_repoll.deadline,
            due_at.checked_add(Duration::from_secs(100))
        );
        let second_fire = tracker.poll(
            due_at + Duration::from_secs(100),
            Some(100),
            Some(snap_b.clone()),
        );
        assert!(
            second_fire.nudge.is_some(),
            "fires again after another full interval"
        );

        // User input / reset clears the episode so the next poll re-seeds.
        tracker.reset();
        let after_input = tracker.poll(due_at + Duration::from_secs(200), Some(100), Some(snap_b));
        assert_eq!(after_input.nudge, None);
        assert_eq!(
            after_input.deadline,
            (due_at + Duration::from_secs(200)).checked_add(Duration::from_secs(100))
        );
    }

    #[test]
    fn the_idle_nudge_names_running_commands_and_subagents() {
        let registry = AgentRegistry::new();
        let task_row = command_task(36, "  shell: gatr job -- cargo nextest run  ");
        let tool_row = BackgroundTask {
            id: 41,
            kind: BackgroundKind::Tool,
            label: "long tool".to_string(),
            ..Default::default()
        };
        let unnamed = command_task(42, "   ");
        let tasks = vec![command_task(35, "z last"), task_row, tool_row, unnamed];
        let (todos, goal, tasks) = state(
            &[
                todo(1, "pending"),
                todo(2, "in_progress"),
                todo(3, "completed"),
                todo(4, "cancelled"),
            ],
            Some(Goal::new("ship the fix".to_string())),
            &tasks,
        );
        // Running sub-agent #7 ("reviewer").
        let mut sub = entry(11);
        sub.bg_id = Some(7);
        sub.label = "reviewer".to_string();
        sub.running = true;
        registry.register(sub);

        let snap = IdleNudgeSnapshot::from_state(&todos, &goal, &tasks, &registry)
            .expect("running work and open TODOs produce a snapshot");
        assert_eq!(snap.unfinished_todos, 2);
        let text = snap.nudge_text();
        assert!(
            text.contains("background command #36: shell: gatr job -- cargo nextest run"),
            "{text}"
        );
        assert!(text.contains("sub-agent #7: reviewer"), "{text}");
        assert!(
            text.contains("background tool call #41: long tool"),
            "{text}"
        );
        assert!(text.contains("background command #42: task #42"), "{text}");
        assert!(text.contains("Active goal: ○ ship the fix."), "{text}");
        assert!(text.contains("Unfinished TODO items: 2."), "{text}");
        assert!(
            text.contains("agent_cancel") && text.contains("session_message"),
            "{text}"
        );
        assert!(
            !text.contains("Your turn was about to end"),
            "not a turn-end demand: {text}"
        );

        // Sorted by id: #7 comes before #35.
        let pos7 = text.find("sub-agent #7").expect("has sub-agent #7");
        let pos35 = text
            .find("background command #35")
            .expect("has command #35");
        assert!(pos7 < pos35, "entries sorted by id: {text}");

        // Without goal / TODO counts, the trailing sentences are omitted.
        let bare = IdleNudgeSnapshot {
            running: vec![IdleWaitTask {
                id: 1,
                kind: BackgroundKind::Command,
                label: "shell: ls".to_string(),
            }],
            unfinished_todos: 0,
            active_goal: None,
        };
        let bare_text = bare.nudge_text();
        assert!(
            !bare_text.contains("Active goal:") && !bare_text.contains("Unfinished TODO items:")
        );
        assert!(
            bare_text.ends_with("tell the user what you did.]"),
            "{bare_text}"
        );
    }

    #[test]
    fn a_done_or_cancelled_row_is_not_a_waiter() {
        let registry = AgentRegistry::new();
        let done_row = BackgroundTask {
            done: true,
            result: Some("done".to_string()),
            delivered: true,
            ..command_task(1, "done command")
        };
        let cancelled_row = BackgroundTask {
            cancelled: true,
            ..command_task(2, "cancelled command")
        };
        let (todos, goal, tasks) = state(
            &[todo(1, "completed"), todo(2, "cancelled")],
            None,
            &[done_row.clone(), cancelled_row],
        );
        assert!(
            IdleNudgeSnapshot::from_state(&todos, &goal, &tasks, &registry).is_none(),
            "completed/cancelled TODOs and finished/cancelled rows are not open work"
        );

        // Completed rows alongside an open TODO do not count as a waiter, but
        // a running command alongside done/cancelled rows does.
        let (todos, goal, tasks) = state(
            &[todo(1, "pending")],
            None,
            &[done_row, command_task(3, "still running")],
        );
        let snap = IdleNudgeSnapshot::from_state(&todos, &goal, &tasks, &registry)
            .expect("running command keeps it eligible");
        assert_eq!(
            snap.running,
            vec![IdleWaitTask {
                id: 3,
                kind: BackgroundKind::Command,
                label: "still running".to_string(),
            }]
        );

        // A running command with open TODOs triggers the idle nudge even though
        // `has_running_subagent` is false.
        assert!(!registry.has_running_subagent());
    }

    #[test]
    fn a_retained_subagent_with_a_queued_steer_is_a_waiter() {
        let registry = AgentRegistry::new();
        let mut sub = entry(12);
        sub.key = 12;
        sub.bg_id = Some(21);
        sub.label = "coder".to_string();
        sub.running = false;
        sub.done = true;
        sub.retention.linger = Some(Arc::new(Notify::new()));
        // Its BackgroundTask row is already done and delivered.
        let done_row = BackgroundTask {
            id: 21,
            kind: BackgroundKind::Task,
            label: "coder".to_string(),
            done: true,
            delivered: true,
            result: Some("earlier report".to_string()),
            ..Default::default()
        };
        registry.register(sub);
        assert!(
            registry.running_subagents().is_empty(),
            "no queued steer yet"
        );

        let (todos, goal, tasks) =
            state(&[todo(1, "pending")], None, std::slice::from_ref(&done_row));
        assert!(
            IdleNudgeSnapshot::from_state(&todos, &goal, &tasks, &registry).is_none(),
            "idle retained sub-agent with empty mailbox is not active work"
        );

        // Queue a steer on the retained sub-agent's mailbox.
        let mailbox = registry
            .with(|entries| {
                entries
                    .iter()
                    .find(|e| e.key == 12)
                    .map(|e| Arc::clone(&e.mailbox))
            })
            .expect("sub-agent registered");
        mailbox.send(crate::Envelope::user(crate::Steer::plain(
            "also check this",
        )));
        assert_eq!(registry.running_subagents().len(), 1);

        let snap = IdleNudgeSnapshot::from_state(&todos, &goal, &tasks, &registry)
            .expect("queued steer on retained sub-agent counts as active work");
        assert_eq!(
            snap.running,
            vec![IdleWaitTask {
                id: 21,
                kind: BackgroundKind::Task,
                label: "coder".to_string(),
            }],
            "sub-agent listed by bg_id despite its Task row being done"
        );

        // When a running Task row also exists, the sub-agent is deduped by bg_id.
        let running_task_row = BackgroundTask {
            done: false,
            result: None,
            ..done_row
        };
        let (todos, goal, tasks) = state(&[todo(1, "pending")], None, &[running_task_row]);
        let snap = IdleNudgeSnapshot::from_state(&todos, &goal, &tasks, &registry)
            .expect("still eligible with a running Task row");
        assert_eq!(snap.running.len(), 1, "deduped by bg_id");
    }

    #[test]
    fn the_registry_snapshot_skips_busy_or_mailbox_pending_entries() {
        let registry = AgentRegistry::new();
        let mut main = entry(crate::MAIN_KEY);
        main.bg_id = None;
        main.label = "main".to_string();
        main.running = false;
        main.todos = Arc::new(Mutex::new(vec![todo(1, "pending")]));
        main.background_tasks = Arc::new(Mutex::new(vec![command_task(36, "shell: build")]));
        registry.register(main);

        assert!(registry.idle_nudge_snapshot(crate::MAIN_KEY).is_some());
        assert!(registry.idle_nudge_snapshot(999).is_none(), "missing entry");

        registry.update(crate::MAIN_KEY, |e| e.compacting = true);
        assert!(
            registry.idle_nudge_snapshot(crate::MAIN_KEY).is_none(),
            "compacting"
        );
        registry.update(crate::MAIN_KEY, |e| {
            e.compacting = false;
            e.running = true;
        });
        assert!(
            registry.idle_nudge_snapshot(crate::MAIN_KEY).is_none(),
            "running"
        );
        registry.update(crate::MAIN_KEY, |e| e.running = false);

        let mailbox = registry
            .with(|entries| {
                entries
                    .iter()
                    .find(|e| e.key == crate::MAIN_KEY)
                    .map(|e| Arc::clone(&e.mailbox))
            })
            .expect("main registered");
        mailbox.send(crate::Envelope::user(crate::Steer::plain(
            "queued user work",
        )));
        assert!(
            registry.idle_nudge_snapshot(crate::MAIN_KEY).is_none(),
            "mailbox queued work"
        );
        mailbox.drain_all();

        registry
            .input_queue(crate::MAIN_KEY)
            .queue_command(crate::QueuedCommand::Compact {
                agent: crate::AgentRef::Main,
                instructions: None,
            })
            .expect("queue command");
        assert!(
            registry.idle_nudge_snapshot(crate::MAIN_KEY).is_none(),
            "held command"
        );
    }
}
