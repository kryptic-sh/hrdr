//! The `agent_release` tool.

use super::*;

/// Outcome of attempting to release one background sub-agent inside
/// [`TaskReleaseTool`].
enum SingleRelease {
    Released { label: Option<String> },
    Running,
    ReportOwed,
    NotSubagent(hrdr_tools::BackgroundKind),
    AlreadyGone,
}

/// Abort the released runs' workers, then stop the background commands their
/// agents started, which are in the agents' own lists.
fn stop_released(to_abort: Vec<tokio::task::JoinHandle<()>>, released: Vec<AgentHandle>) {
    for worker in to_abort {
        worker.abort();
    }
    for agent in released {
        agent.retire_background_work();
    }
}

/// `task_release`: drop a finished sub-agent's live state (its `Agent`,
/// mailbox, transcript handle, and background row) on demand instead of waiting
/// out its retention window.
pub(crate) struct TaskReleaseTool {
    pub(crate) bg_handles: BgHandles,
    pub(crate) live: AgentRegistry,
}

impl TaskReleaseTool {
    /// Release one background sub-agent while `handles` and `tasks` are held
    /// (in the crate's lock order: `handles` before `background_tasks`, and
    /// `AgentRegistry` inside `background_tasks`). Any lingering worker handle
    /// is pushed onto `to_abort`, and the released agent onto `released`, so the
    /// caller aborts the one and stops the other's commands after dropping
    /// locks.
    fn release_one_locked(
        &self,
        handles: &mut Vec<(u64, tokio::task::JoinHandle<()>)>,
        tasks: &mut Vec<hrdr_tools::BackgroundTask>,
        id: u64,
        to_abort: &mut Vec<tokio::task::JoinHandle<()>>,
        released: &mut Vec<AgentHandle>,
    ) -> SingleRelease {
        let row = tasks.iter().find(|t| t.id == id);
        if let Some(t) = row
            && t.kind != hrdr_tools::BackgroundKind::Task
        {
            return SingleRelease::NotSubagent(t.kind);
        }
        let row_exists = row.is_some();
        let row_running = row.is_some_and(|t| !t.done && !t.cancelled);
        let row_owed = row.is_some_and(hrdr_tools::report_is_owed);
        let row_label = row.map(|t| t.label.clone());

        if row_running {
            return SingleRelease::Running;
        }
        if row_owed {
            return SingleRelease::ReportOwed;
        }

        let entry_info = self.live.with(|entries| {
            entries.iter().find(|e| e.bg_id == Some(id)).map(|e| {
                let identity = e.transcript_dir.as_ref().zip(
                    e.transcript_stem
                        .as_ref()
                        .map(|stem| stem.as_str().to_string()),
                );
                let identity = identity.map(|(dir, stem)| (dir.relative().clone(), stem));
                (e.key, e.label.clone(), e.agent.loaded().cloned(), identity)
            })
        });
        // The worker is aborted below, which drops its end-of-run stamp, so a
        // released run's persisted pointer is stamped here, unless its settle
        // already did: with the time its row finished, which is when the run
        // settled, or now when it has none.
        let finished_at = row
            .and_then(|t| t.finished_at)
            .unwrap_or_else(std::time::SystemTime::now);
        if let Some((key, entry_label, agent, identity)) = entry_info {
            match self.live.release(key, row_owed) {
                crate::ReleaseOutcome::Released => {
                    tasks.retain(|t| t.id != id);
                    if let Some(pos) = handles.iter().position(|(hid, _)| *hid == id) {
                        to_abort.push(handles.remove(pos).1);
                    }
                    self.live
                        .mark_subagent_released(id, identity.as_ref(), finished_at);
                    released.extend(agent);
                    return SingleRelease::Released {
                        label: row_label.or(Some(entry_label)),
                    };
                }
                crate::ReleaseOutcome::Running => return SingleRelease::Running,
                crate::ReleaseOutcome::ReportOwed => return SingleRelease::ReportOwed,
                crate::ReleaseOutcome::NotFound => {}
            }
        }

        if row_exists {
            tasks.retain(|t| t.id != id);
            if let Some(pos) = handles.iter().position(|(hid, _)| *hid == id) {
                to_abort.push(handles.remove(pos).1);
            }
            self.live.mark_subagent_released(id, None, finished_at);
            SingleRelease::Released { label: row_label }
        } else {
            SingleRelease::AlreadyGone
        }
    }
}

#[async_trait::async_trait]
impl hrdr_tools::Tool for TaskReleaseTool {
    fn name(&self) -> &'static str {
        "agent_release"
    }
    fn description(&self) -> &'static str {
        "Release a finished background sub-agent (or all releasable finished sub-agents with \
         `all: true`), ending its retention window now. Drops its live agent, mailbox, and \
         background row, and stops the background commands it still runs, while leaving its \
         transcript on disk untouched. Refuses a running sub-agent (use `agent_cancel` to stop \
         one) and refuses a sub-agent whose report has not been delivered yet."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "integer",
                    "description": "The finished sub-agent task id to release, as returned by `agent`."
                },
                "all": {
                    "type": "boolean",
                    "description": "Release every finished sub-agent whose report has already been delivered (default: false)."
                }
            }
        })
    }
    fn read_only(&self) -> bool {
        false
    }
    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &hrdr_tools::ToolContext,
    ) -> anyhow::Result<String> {
        let all = match args.get("all") {
            None | Some(serde_json::Value::Null) => false,
            Some(v) => v.as_bool().ok_or_else(|| {
                anyhow::anyhow!("agent_release expects boolean `all` or an `id`.")
            })?,
        };
        let id = match args.get("id") {
            None | Some(serde_json::Value::Null) => None,
            Some(v) => Some(hrdr_tools::id_arg("id", v).map_err(|e| {
                anyhow::anyhow!("agent_release {e}. {}", running_tasks_hint(&self.live))
            })?),
        };
        if all && id.is_some() {
            anyhow::bail!("agent_release takes either `id` or `all: true`, not both.");
        }
        if !all && id.is_none() {
            anyhow::bail!("agent_release needs either an `id` or `all: true`.");
        }

        if let Some(id) = id {
            let mut to_abort = Vec::new();
            let mut released = Vec::new();
            let outcome = {
                // Lock order: `handles` before `background_tasks`, matching
                // `register_background_task` and `TaskCancelTool`.
                let mut handles = self
                    .bg_handles
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut tasks = ctx
                    .background_tasks
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                self.release_one_locked(&mut handles, &mut tasks, id, &mut to_abort, &mut released)
            };
            stop_released(to_abort, released);
            return match outcome {
                SingleRelease::Released { label } => {
                    let who = match label {
                        Some(l) if !l.is_empty() => format!("background task #{id} ({l})"),
                        _ => format!("background task #{id}"),
                    };
                    Ok(format!(
                        "Released {who}: dropped its live agent, mailbox, and background row. \
                         Its transcript on disk remains."
                    ))
                }
                SingleRelease::Running => anyhow::bail!(
                    "background task #{id} is still running and cannot be released — use \
                     `agent_cancel` to stop a running task."
                ),
                SingleRelease::ReportOwed => anyhow::bail!(
                    "background task #{id} cannot be released: its report has not been delivered \
                     yet."
                ),
                SingleRelease::NotSubagent(kind) => {
                    let noun = match kind {
                        hrdr_tools::BackgroundKind::Command => "background command",
                        hrdr_tools::BackgroundKind::Tool => "detached tool call",
                        hrdr_tools::BackgroundKind::WatchRun { .. } => "watch's run report",
                        hrdr_tools::BackgroundKind::Task => "sub-agent",
                    };
                    anyhow::bail!(
                        "#{id} is a {noun}, not a sub-agent — `agent_release` only applies to \
                         finished sub-agents."
                    )
                }
                SingleRelease::AlreadyGone => Ok(format!(
                    "Background task #{id} is already gone — nothing to release."
                )),
            };
        }

        let mut to_abort = Vec::new();
        let mut released = Vec::new();
        let (released_ids, skipped_running, skipped_owed) = {
            let mut handles = self
                .bg_handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut tasks = ctx
                .background_tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut candidates: Vec<u64> = tasks
                .iter()
                .filter(|t| t.kind == hrdr_tools::BackgroundKind::Task)
                .map(|t| t.id)
                .collect();
            for (_, bg_id, _) in self.live.background_subagents() {
                candidates.push(bg_id);
            }
            candidates.sort_unstable();
            candidates.dedup();

            let mut released_ids = Vec::new();
            let mut skipped_running = 0usize;
            let mut skipped_owed = 0usize;
            for cid in candidates {
                match self.release_one_locked(
                    &mut handles,
                    &mut tasks,
                    cid,
                    &mut to_abort,
                    &mut released,
                ) {
                    SingleRelease::Released { .. } => released_ids.push(cid),
                    SingleRelease::Running => skipped_running += 1,
                    SingleRelease::ReportOwed => skipped_owed += 1,
                    SingleRelease::NotSubagent(_) | SingleRelease::AlreadyGone => {}
                }
            }
            (released_ids, skipped_running, skipped_owed)
        };
        stop_released(to_abort, released);

        let mut skipped = Vec::new();
        if skipped_running > 0 {
            skipped.push(format!("{skipped_running} still running"));
        }
        if skipped_owed > 0 {
            skipped.push(format!("{skipped_owed} with an undelivered report"));
        }
        let skip_note = if skipped.is_empty() {
            String::new()
        } else {
            format!(" Skipped: {}.", skipped.join(", "))
        };
        let n = released_ids.len();
        if n == 0 {
            if skipped.is_empty() {
                Ok("Released 0 sub-agents: no finished sub-agents were retained.".to_string())
            } else {
                Ok(format!("Released 0 sub-agents.{skip_note}"))
            }
        } else {
            let noun = if n == 1 { "sub-agent" } else { "sub-agents" };
            let ids: Vec<String> = released_ids.iter().map(|id| format!("#{id}")).collect();
            Ok(format!(
                "Released {n} {noun} ({}): dropped live agent state and background rows; \
                 transcripts on disk remain.{skip_note}",
                ids.join(", ")
            ))
        }
    }
}
