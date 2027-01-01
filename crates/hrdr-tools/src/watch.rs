//! The shared repeating-watch machinery: the repeat identity ([`RepeatSpec`],
//! [`WatchId`]) a row carries, the outcome of one run ([`WatchRunOutcome`]),
//! and the reporting path that pushes a `WatchRun` row per reported run with
//! its pacing and saved-output limits.

use std::{
    fmt,
    time::Duration,
};

use crate::ToolContext;

/// The identity of a repeating watch row: what restarts after every successful
/// run, and what a resume names as stopped.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepeatSpec {
    /// A `shell` repeating watch, keeping the whole command: the row's label is
    /// cut short, and a resumed session is told what stopped.
    Command(String),
    /// A native watch, named by its persisted watch id. It has no command to
    /// print on resume.
    Watch(WatchId),
}

/// The persisted id of a native watch, minted and owned by the tool that runs
/// it (no `shell` watch has one). Its spelling names the watch in its state
/// directory.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct WatchId(String);

impl WatchId {
    /// The watch id spelled `id` in its persisted state.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
}

impl fmt::Display for WatchId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What one run of a repeating watch came to: the shared runner's per-run
/// result.
///
/// A `shell` run maps exit 0 to [`Report`](Self::Report) and any other end to
/// [`Stop`](Self::Stop); a native watch can also return
/// [`Quiet`](Self::Quiet) for a tick with nothing to tell the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchRunOutcome {
    /// The run produced text for the model, delivered as a `WatchRun` row that
    /// wakes it.
    Report(String),
    /// The run had nothing to report: no row is pushed and nothing wakes, and a
    /// repeating watch keeps listening.
    Quiet,
    /// The watch is over, with the text its last report settles with.
    Stop(String),
}

/// The shortest time between two starts of a repeating watch.
///
/// Every run that exits 0 wakes the model, and a wake costs a request that
/// carries the whole context, so a command that exits 0 at once must not run as
/// fast as it can. Ten seconds caps that at six wakes a minute, about as fast as
/// a model takes its turns, and is a delay a mailbox can bear: a run that
/// waited longer than this for its event starts again at once.
pub const WATCH_REPEAT_MIN_INTERVAL: Duration = Duration::from_secs(10);

/// How many saved outputs of its runs a repeating watch keeps.
///
/// Each run over the display cap saves its whole output, in a directory that is
/// often memory, and a watch can run for days. Five leaves the model time to read
/// a file after it was told of it, since each run waits until the report of the
/// one before was delivered.
pub const WATCH_KEPT_OUTPUTS: usize = 5;

/// The one-line preview of `command` a background command's label and its
/// start acknowledgement both carry.
pub fn command_preview(command: &str) -> String {
    crate::truncate(command.trim(), 60).replace(['\n', '\r'], " ")
}

/// Deliver one successful run of repeating watch `watch` as a finished row of
/// its own, which wakes the model while the watch's row stays running.
///
/// Returns what resolves once that row is gone, or `None` when the watch was
/// cancelled or cleared: nothing is pushed and the caller stops. The check and
/// the push share one lock with [`crate::cancel_background_task`], so a cancel
/// either comes first and is seen here, or comes after and discards this report.
pub fn deliver_watch_run(
    bg_ctx: &ToolContext,
    watch: u64,
    run_number: u64,
    command: &str,
    mut report: String,
) -> Option<tokio::sync::oneshot::Receiver<()>> {
    report.push_str(&format!(
        "\n[watch #{watch} is still listening and wakes you again on its own: do not start it \
         again. `agent_cancel {watch}` ends it.]"
    ));
    let mut v = bg_ctx
        .background_tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !v.iter().any(|t| t.id == watch && !t.cancelled) {
        return None;
    }
    let (on_removed, removed) = tokio::sync::oneshot::channel();
    let id = bg_ctx.ids.next();
    if bg_ctx.shell_failure() {
        bg_ctx.record_background_shell_failure(id);
    }
    v.push(crate::BackgroundTask {
        id,
        kind: crate::BackgroundKind::WatchRun { watch },
        label: format!(
            "watch #{watch} run {run_number}: {}",
            crate::background::compact_command(command)
        ),
        done: true,
        result: Some(report),
        finished_at: Some(std::time::SystemTime::now()),
        on_removed: Some(std::sync::Arc::new(on_removed)),
        ..Default::default()
    });
    Some(removed)
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        Mutex,
    };

    use super::*;
    use crate::{
        BackgroundKind,
        BackgroundTask,
        ToolContext,
    };

    /// The row a reported run gets names the script that ran, not the whole
    /// absolute command line the watch was started with.
    #[test]
    fn a_watch_runs_report_row_carries_the_compact_command() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ToolContext::new(dir.path());
        ctx.background_tasks = Arc::new(Mutex::new(vec![BackgroundTask {
            id: 3,
            label: "watch: listen".to_string(),
            ..Default::default()
        }]));

        let _removed = deliver_watch_run(
            &ctx,
            3,
            1,
            "python3 /opt/watch/watch_issue.py --repo x",
            "output".to_string(),
        )
        .expect("the watch is still listening");

        let tasks = ctx.background_tasks.lock().unwrap();
        let row = tasks
            .iter()
            .find(|task| task.kind == BackgroundKind::WatchRun { watch: 3 })
            .expect("the run has a row of its own");
        assert_eq!(row.label, "watch #3 run 1: watch_issue.py --repo x");
    }
}
