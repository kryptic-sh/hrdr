//! Detached background `shell` command rows and popup text shared by hrdr's
//! frontends.
//!
//! The live registry ([`hrdr_tools::ToolContext::background_tasks`]) holds every
//! kind of detached work — sub-agents, crons, commands and tool calls moved to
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
//! Slice 1 of [the background panel plan](../../../docs/plan/04-background-panel.md)
//! has no persistent selection: the popup is a snapshot of the entry taken when
//! it opens, so a running command shows its `log` and a finished one its `log`
//! and `result`.

use std::sync::Mutex;

use hrdr_tools::{BackgroundKind, BackgroundTask};

/// Most rows the live panel renders before folding the rest into one `… N more`
/// row that opens the full `/background` list.
pub const BACKGROUND_PANEL_MAX_ROWS: usize = 5;

/// One running command's panel row. Built under the registry lock, so the
/// frontend formats it without touching the registry (or copying the log).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundRow {
    /// The `BackgroundTask::id` a click and `/background <id>` both name.
    pub id: u64,
    /// The label `ShellTool` writes: `<command type>: <command preview>`.
    pub label: String,
    /// The last non-empty line of `log`, if output has arrived.
    pub last_line: Option<String>,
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
/// Sub-agents and crons are left out: they have rows of their own, and a command
/// panel that listed them would count things it cannot show the output of.
pub fn running_rows(tasks: &Mutex<Vec<BackgroundTask>>) -> Vec<BackgroundRow> {
    tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|task| is_running_command(task))
        .map(|task| BackgroundRow {
            id: task.id,
            label: task.label.clone(),
            last_line: last_log_line(&task.log),
        })
        .collect()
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

/// The bare `/background` snapshot: every detached command with its id, label
/// and status, or an info line when the registry holds none. The info line is
/// owned here so the empty-list toast and the popup body cannot drift.
pub fn background_list_text(tasks: &[BackgroundTask]) -> String {
    if tasks.is_empty() {
        return "no background commands".to_string();
    }
    let mut text = format!("background commands ({})", tasks.len());
    for task in tasks {
        text.push_str(&format!(
            "\n  #{} {} — {}",
            task.id,
            task.label,
            task.status().as_str()
        ));
    }
    text
}

/// One command's detail popup: what it is and its state, then its `log` —
/// followed by its `result` only once it has finished, since a running command
/// has none to show yet.
pub fn background_detail_text(task: &BackgroundTask) -> String {
    let mut text = format!(
        "background command #{} ({}) — {}\n{}",
        task.id,
        task.command_type.as_str(),
        task.status().as_str(),
        task.label
    );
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

    /// Only commands are snapshotted; a sub-agent or cron sharing the registry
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
                id: 3,
                kind: BackgroundKind::Cron,
                label: "reminder".to_string(),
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

    /// The shared predicate: a running task, a running cron and a finished
    /// command are all not rows — only the running command is. Both the panel
    /// and the status count read this same rule.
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
                id: 2,
                kind: BackgroundKind::Cron,
                label: "reminder".to_string(),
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
}
