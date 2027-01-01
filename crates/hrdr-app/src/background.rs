//! Detached background `shell` command rows and popup text shared by hrdr's
//! frontends.
//!
//! The live registry ([`hrdr_tools::ToolContext::background_tasks`]) holds every
//! kind of detached work — sub-agents, commands and tool calls moved to
//! the background — under one lock.
//! [`running_rows`] is the snapshot a live panel renders: it keeps only running
//! commands, and copies just what a row shows (id, label and the log's last
//! non-empty line) under the lock, so a panel can lay out and format
//! rows after it is released. Rendering while holding it would stall every tool
//! call that pushes or streams into the registry; cloning whole tasks would copy
//! the full accumulated log on every frame.
//!
//! The `BackgroundKind::Command` filter lives here so the panel, the status-bar
//! count and the `/background` list cannot disagree about which entries are
//! commands; the panel and the count additionally require one to be running.
//!
//! Slice 3 of [the background panel plan](../../../docs/plan/04-background-panel.md)
//! aggregates commands across every live agent in the session (main + sub-agents)
//! via [`BackgroundSource`] slices, adds keyboard selection in `/background`,
//! and refreshes detail popups live on every render.

use std::sync::{
    Arc,
    Mutex,
};

use hrdr_tools::{
    BackgroundKind,
    BackgroundTask,
};

/// One agent's background-task registry paired with its owning display label
/// (`None` for the session's main agent, `Some("task#N (label)")` for a
/// delegated sub-agent).
pub type BackgroundSource = (Option<String>, Arc<Mutex<Vec<BackgroundTask>>>);

/// Most rows the live panel renders before folding the rest into one `… N more`
/// row that opens the full `/background` list.
pub const BACKGROUND_PANEL_MAX_ROWS: usize = 5;

/// One running command's panel row. Built under the registry lock, so the
/// frontend formats it without touching the registry (or copying the log).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundRow {
    /// The `BackgroundTask::id` a click and `/background <id>` both name.
    pub id: u64,
    /// Owning sub-agent display label, or `None` for the main agent.
    pub owner: Option<String>,
    /// The label `ShellTool` writes: `<command type>: <command preview>`.
    pub label: String,
    /// The last non-empty line of `log`, if output has arrived.
    pub last_line: Option<String>,
}

/// A snapshotted detached command paired with its owning agent's display label.
#[derive(Debug, Clone)]
pub struct BackgroundCommandSnapshot {
    /// Owning sub-agent display label, or `None` for the main agent.
    pub owner: Option<String>,
    pub task: BackgroundTask,
}

/// Whether a registry entry is a detached command that has not finished or been
/// cancelled — the only kind the command panel lists and the status bar counts.
pub fn is_running_command(task: &BackgroundTask) -> bool {
    task.kind == BackgroundKind::Command && !task.done && !task.cancelled
}

/// The log's last non-empty line, trimmed. Scanned here, under the lock, so the
/// frontend never clones the whole accumulated log to show one row.
fn last_log_line(log: &str) -> Option<String> {
    log.lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

/// Snapshot the running detached commands, cloned field-by-field under the lock.
/// Sub-agents are left out: they have rows of their own, and a command
/// panel that listed them would count things it cannot show the output of.
pub fn running_rows(tasks: &Mutex<Vec<BackgroundTask>>) -> Vec<BackgroundRow> {
    tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|task| is_running_command(task))
        .map(|task| BackgroundRow {
            id: task.id,
            owner: None,
            label: task.label.clone(),
            last_line: last_log_line(&task.log),
        })
        .collect()
}

/// Snapshot the running detached commands across every agent in the session
/// (main + delegated sub-agents). Each registry lock is taken and released
/// individually, never held across rendering or across another registry lock.
pub fn running_rows_across(sources: &[BackgroundSource]) -> Vec<BackgroundRow> {
    let mut rows = Vec::new();
    for (owner, tasks) in sources {
        let guard = tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for task in guard.iter().filter(|task| is_running_command(task)) {
            rows.push(BackgroundRow {
                id: task.id,
                owner: owner.clone(),
                label: task.label.clone(),
                last_line: last_log_line(&task.log),
            });
        }
    }
    rows
}

/// How many detached commands are still running across every agent in the
/// session — what the status bar counts.
pub fn running_count_across(sources: &[BackgroundSource]) -> usize {
    sources.iter().map(|(_, tasks)| running_count(tasks)).sum()
}

/// Snapshot every detached `BackgroundKind::Command` entry across the session,
/// preserving each command's owning agent label.
pub fn command_tasks_across(sources: &[BackgroundSource]) -> Vec<BackgroundCommandSnapshot> {
    let mut entries = Vec::new();
    for (owner, tasks) in sources {
        let guard = tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for task in guard
            .iter()
            .filter(|task| task.kind == BackgroundKind::Command)
        {
            entries.push(BackgroundCommandSnapshot {
                owner: owner.clone(),
                task: task.clone(),
            });
        }
    }
    entries
}

/// Clone the one detached command named by `(id, owner)` across the session.
/// `owner` selects the matching mode:
/// - `None`: wildcard across every registry (first match wins, main agent
///   first — used for bare `/background <id>`).
/// - `Some(None)`: main agent registry only.
/// - `Some(Some(expected))`: only the sub-agent registry with that owner label.
pub fn background_command_across(
    sources: &[BackgroundSource],
    id: u64,
    owner: Option<Option<&str>>,
) -> Option<BackgroundCommandSnapshot> {
    for (source_owner, tasks) in sources {
        if let Some(expected) = owner
            && source_owner.as_deref() != expected
        {
            continue;
        }
        let guard = tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(task) = guard
            .iter()
            .find(|task| task.kind == BackgroundKind::Command && task.id == id)
        {
            return Some(BackgroundCommandSnapshot {
                owner: source_owner.clone(),
                task: task.clone(),
            });
        }
    }
    None
}

/// How many detached commands are still running — what the status bar counts.
pub fn running_count(tasks: &Mutex<Vec<BackgroundTask>>) -> usize {
    tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|task| is_running_command(task))
        .count()
}

/// Snapshot every detached `BackgroundKind::Command` entry, cloned under the
/// registry lock. This backs the full `/background` list, which names finished
/// commands too.
pub fn command_tasks(tasks: &Mutex<Vec<BackgroundTask>>) -> Vec<BackgroundTask> {
    tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|task| task.kind == BackgroundKind::Command)
        .cloned()
        .collect()
}

/// Clone the one detached command `id` names, if the registry still holds it —
/// the detail popup path, which must not copy every other command's log.
pub fn background_command(tasks: &Mutex<Vec<BackgroundTask>>, id: u64) -> Option<BackgroundTask> {
    tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|task| task.kind == BackgroundKind::Command && task.id == id)
        .cloned()
}

/// Format one `/background` list row, including `[owner]` for a sub-agent's
/// command so session-wide lists stay unambiguous. The label is the compact
/// display form ([`hrdr_tools::compact_background_label`]) the live panel shows,
/// so the list and the panel read alike; the detail popup keeps the full
/// command.
pub fn format_background_list_row(task: &BackgroundTask, owner: Option<&str>) -> String {
    let label = hrdr_tools::compact_background_label(&task.label);
    match owner {
        Some(owner) => format!(
            "#{} [{}] {} — {}",
            task.id,
            owner,
            label,
            task.status().as_str()
        ),
        None => format!("#{} {} — {}", task.id, label, task.status().as_str()),
    }
}

/// The bare `/background` list across session-wide snapshots: every detached
/// command with its id, optional sub-agent owner, label and status, or an info
/// line when the session holds none.
pub fn background_list_text_entries(entries: &[BackgroundCommandSnapshot]) -> String {
    if entries.is_empty() {
        return "no background commands".to_string();
    }
    let mut text = format!("background commands ({})", entries.len());
    for entry in entries {
        text.push_str("\n  ");
        text.push_str(&format_background_list_row(
            &entry.task,
            entry.owner.as_deref(),
        ));
    }
    text
}

/// The bare `/background` snapshot: every detached command with its id, label
/// and status, or an info line when the registry holds none. The info line is
/// owned here so the empty-list toast and the popup body cannot drift.
pub fn background_list_text(tasks: &[BackgroundTask]) -> String {
    if tasks.is_empty() {
        return "no background commands".to_string();
    }
    let mut text = format!("background commands ({})", tasks.len());
    for task in tasks {
        text.push_str("\n  ");
        text.push_str(&format_background_list_row(task, None));
    }
    text
}

/// One command's detail popup, naming its owning sub-agent when it was spawned
/// outside the main agent: what it is and its state, then its `log` — followed
/// by its `result` only once it has finished, since a running command has none
/// to show yet.
pub fn background_detail_text_with_owner(task: &BackgroundTask, owner: Option<&str>) -> String {
    let mut text = match owner {
        Some(owner) => format!(
            "background command #{} ({}) [{}] — {}\n{}",
            task.id,
            task.command_type.as_str(),
            owner,
            task.status().as_str(),
            task.label
        ),
        None => format!(
            "background command #{} ({}) — {}\n{}",
            task.id,
            task.command_type.as_str(),
            task.status().as_str(),
            task.label
        ),
    };
    text.push_str("\n\nlog:\n");
    let log = task.log.trim_end();
    text.push_str(if log.is_empty() {
        "(no output yet)"
    } else {
        log
    });
    if task.done {
        text.push_str("\n\nresult:\n");
        let result = task
            .result
            .as_deref()
            .map(str::trim_end)
            .filter(|result| !result.is_empty())
            .unwrap_or("(no result recorded)");
        text.push_str(result);
    }
    text
}

/// One command's detail popup: what it is and its state, then its `log` —
/// followed by its `result` only once it has finished, since a running command
/// has none to show yet.
pub fn background_detail_text(task: &BackgroundTask) -> String {
    background_detail_text_with_owner(task, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hrdr_tools::ShellCommandType;

    fn task(id: u64, label: &str, log: &str) -> BackgroundTask {
        BackgroundTask {
            id,
            kind: BackgroundKind::Command,
            command_type: ShellCommandType::Watch,
            label: label.to_string(),
            log: log.to_string(),
            ..Default::default()
        }
    }

    /// Only commands are snapshotted; a sub-agent sharing the registry
    /// is not a row the command panel can show anything useful about.
    #[test]
    fn command_tasks_keeps_only_background_commands() {
        let registry = Mutex::new(vec![
            task(1, "watch: cargo test", ""),
            BackgroundTask {
                id: 2,
                label: "reviewer".to_string(),
                ..Default::default()
            },
            BackgroundTask {
                id: 4,
                kind: BackgroundKind::Tool,
                label: "shell: cargo test".to_string(),
                ..Default::default()
            },
        ]);
        let ids: Vec<u64> = command_tasks(&registry).iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![1]);
    }

    /// The shared predicate: a running sub-agent, a running detached call and
    /// a finished command are not rows — only the running command is. Both the
    /// panel and the status count read this same rule.
    #[test]
    fn running_rows_and_count_keep_only_running_commands() {
        let registry = Mutex::new(vec![
            BackgroundTask {
                id: 1,
                kind: BackgroundKind::Task,
                label: "reviewer".to_string(),
                ..Default::default()
            },
            BackgroundTask {
                id: 3,
                done: true,
                ..task(3, "shell: finished", "done\n")
            },
            task(4, "shell: cargo test", "first line\n\nlast line\n"),
            BackgroundTask {
                id: 5,
                kind: BackgroundKind::Tool,
                label: "github_search: crash".to_string(),
                ..Default::default()
            },
        ]);

        let rows = running_rows(&registry);
        assert_eq!(rows.len(), 1, "only the running command is a row: {rows:?}");
        let row = &rows[0];
        assert_eq!(row.id, 4);
        assert_eq!(row.label, "shell: cargo test");
        assert_eq!(row.last_line.as_deref(), Some("last line"));

        assert_eq!(running_count(&registry), 1);
    }

    /// A command with no output has no last line — not an empty one.
    #[test]
    fn a_row_without_output_has_no_last_line() {
        let registry = Mutex::new(vec![task(7, "shell: sleep 30", "\n  \n")]);
        let rows = running_rows(&registry);
        assert_eq!(rows[0].last_line, None);
    }

    #[test]
    fn the_list_names_every_command_with_its_status() {
        let mut running = task(1, "shell: make", "");
        running.log = "building".to_string();
        let mut done = task(2, "verify: cargo test", "ok");
        done.done = true;
        let text = background_list_text(&[running, done]);
        assert!(text.contains("#1 shell: make — running"), "{text}");
        assert!(text.contains("#2 verify: cargo test — done"), "{text}");

        assert_eq!(background_list_text(&[]), "no background commands");
    }

    /// A running command has no result yet, so its detail is log-only; the
    /// finished one appends the result.
    #[test]
    fn the_detail_shows_the_log_and_only_a_finished_commands_result() {
        let mut t = task(3, "watch: cargo build", "");
        let running = background_detail_text(&t);
        assert!(running.contains("#3 (watch) — running"), "{running}");
        assert!(running.contains("log:\n(no output yet)"), "{running}");
        assert!(!running.contains("result:"), "{running}");

        t.done = true;
        t.log = "error: boom".to_string();
        t.result = Some("exit status: 1".to_string());
        let finished = background_detail_text(&t);
        assert!(finished.contains("error: boom"), "{finished}");
        assert!(finished.contains("result:\nexit status: 1"), "{finished}");
    }

    #[test]
    fn session_wide_helpers_aggregate_main_and_subagent_commands_with_owners() {
        let main_reg = Arc::new(Mutex::new(vec![task(
            1,
            "shell: cargo check",
            "checking\n",
        )]));
        let mut sub_done = task(2, "verify: cargo test", "ok\n");
        sub_done.done = true;
        let sub_reg = Arc::new(Mutex::new(vec![
            task(3, "watch: cargo test", "watching\n"),
            sub_done,
        ]));
        let sources: Vec<BackgroundSource> = vec![
            (None, main_reg),
            (Some("task#4 (reviewer)".to_string()), sub_reg),
        ];

        assert_eq!(running_count_across(&sources), 2);
        let rows = running_rows_across(&sources);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, 1);
        assert_eq!(rows[0].owner, None);
        assert_eq!(rows[1].id, 3);
        assert_eq!(rows[1].owner.as_deref(), Some("task#4 (reviewer)"));

        let all = command_tasks_across(&sources);
        assert_eq!(all.len(), 3);
        let list = background_list_text_entries(&all);
        assert!(list.contains("background commands (3)"), "{list}");
        assert!(list.contains("#1 shell: cargo check — running"), "{list}");
        assert!(
            list.contains("#3 [task#4 (reviewer)] watch: cargo test — running"),
            "{list}"
        );
        assert!(
            list.contains("#2 [task#4 (reviewer)] verify: cargo test — done"),
            "{list}"
        );

        let found = background_command_across(&sources, 3, None).expect("sub-agent command found");
        assert_eq!(found.owner.as_deref(), Some("task#4 (reviewer)"));
        let detail = background_detail_text_with_owner(&found.task, found.owner.as_deref());
        assert!(
            detail.contains("#3 (watch) [task#4 (reviewer)] — running"),
            "{detail}"
        );
    }

    #[test]
    fn background_command_across_distinguishes_exact_owner_from_wildcard() {
        let main_reg = Arc::new(Mutex::new(vec![task(7, "shell: main job", "main\n")]));
        let sub_reg = Arc::new(Mutex::new(vec![task(7, "shell: sub job", "sub\n")]));
        let sources: Vec<BackgroundSource> = vec![
            (None, main_reg.clone()),
            (Some("task#2 (coder)".to_string()), sub_reg),
        ];

        let main_only =
            background_command_across(&sources, 7, Some(None)).expect("main command found");
        assert_eq!(main_only.owner, None);
        assert_eq!(main_only.task.label, "shell: main job");

        let sub_only = background_command_across(&sources, 7, Some(Some("task#2 (coder)")))
            .expect("sub-agent command found");
        assert_eq!(sub_only.owner.as_deref(), Some("task#2 (coder)"));
        assert_eq!(sub_only.task.label, "shell: sub job");

        let wildcard = background_command_across(&sources, 7, None).expect("wildcard match");
        assert_eq!(wildcard.owner, None);

        // Once the main-agent command is purged, exact main lookup returns None
        // rather than silently jumping to the sub-agent command with the same id,
        // while wildcard still finds the sub-agent command.
        main_reg.lock().unwrap().clear();
        assert!(background_command_across(&sources, 7, Some(None)).is_none());
        let wildcard_after =
            background_command_across(&sources, 7, None).expect("wildcard falls through to sub");
        assert_eq!(wildcard_after.owner.as_deref(), Some("task#2 (coder)"));
    }

    /// The `/background` list shows the compact label the live panel shows,
    /// while the detail popup keeps the full command line the command was
    /// started with.
    #[test]
    fn the_list_row_shows_the_compact_label_and_the_detail_keeps_the_full_command() {
        let task = task(8, "watch: python3 /opt/watch/watch_issue.py --repo x", "");
        let list = background_list_text(std::slice::from_ref(&task));
        assert!(
            list.contains("#8 watch: watch_issue.py --repo x — running"),
            "{list}"
        );
        assert!(!list.contains("/opt/watch"), "{list}");

        let detail = background_detail_text(&task);
        assert!(
            detail.contains("watch: python3 /opt/watch/watch_issue.py --repo x"),
            "{detail}"
        );
    }
}
