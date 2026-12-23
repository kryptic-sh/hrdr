//! What the parent is told about its runs: the ids that would work and what
//! each sub-agent is doing.

use super::*;

/// The required `id` argument of the agent tool `tool`, read by
/// [`hrdr_tools::id_arg`]. A missing or unreadable one is refused with the ids
/// that would work ([`running_tasks_hint`]).
pub(super) fn required_id_arg(
    tool: &str,
    args: &serde_json::Value,
    live: &AgentRegistry,
) -> anyhow::Result<u64> {
    let refused = match args.get("id") {
        None | Some(serde_json::Value::Null) => {
            format!("{tool} needs an `id` — the one `agent` returned when it started the run")
        }
        Some(value) => match hrdr_tools::id_arg("id", value) {
            Ok(id) => return Ok(id),
            Err(e) => format!("{tool} {e}"),
        },
    };
    anyhow::bail!("{refused}. {}", running_tasks_hint(live))
}

/// What is still running or still steerable, for an error path that has to answer
/// "then which id?".
///
/// `task_list` used to be a tool, and removing it left a real gap: a model that
/// loses an id — compaction dropped the `task` result, or it simply misremembers —
/// had nothing to ask. So the listing moved into the errors that need it. The
/// information now arrives exactly when it is wanted and costs nothing when it is
/// not, rather than sitting behind a schema entry the model reconsidered every turn.
///
/// Two groups, because they answer differently: a run in flight takes a steer, and
/// so does a **finished but retained** one — its id still works, which is why the
/// empty case may only claim that nothing is running, never that no id will work,
/// unless both groups are empty.
pub(super) fn running_tasks_hint(live: &AgentRegistry) -> String {
    let background = background_activity(live);
    let (mut running, mut retained) = live.with(|entries| {
        let mut running: Vec<String> = Vec::new();
        let mut retained: Vec<String> = Vec::new();
        for e in entries {
            let Some(id) = e.bg_id else { continue };
            let row = match tool_activity(e, background.get(&e.key)) {
                Some(activity) => format!("#{id} {} ({activity})", e.label),
                None => format!("#{id} {}", e.label),
            };
            if e.running {
                running.push(row);
            } else if e.retention.linger.is_some() {
                // Settled, and its task is still waiting on a prompt: addressable
                // for its retention window. What it left running in the
                // background is shown too: a settled run can still own a
                // command that is stuck.
                retained.push(row);
            }
        }
        (running, retained)
    });
    running.sort();
    retained.sort();
    if running.is_empty() && retained.is_empty() {
        return "Nothing is running and no finished run is still steerable, so no id will work — \
                do not retry with another number. Results are delivered to you automatically \
                when a task finishes."
            .to_string();
    }
    let mut parts = Vec::new();
    if running.is_empty() {
        // True, and worth saying: no turn is in flight. The steerable ids below
        // still work, so this must not go on to claim otherwise.
        parts.push("Nothing is running right now.".to_string());
    } else {
        parts.push(format!("Running now: {}.", running.join(", ")));
    }
    if !retained.is_empty() {
        parts.push(format!(
            "Finished but still steerable: {}.",
            retained.join(", ")
        ));
    }
    parts.join(" ")
}

/// How much of a running sub-agent's last output line its parent is shown
/// ([`tool_activity`]).
const LAST_OUTPUT_LINE_MAX_CHARS: usize = 160;

/// What sub-agent `e` is doing right now, for a parent that cannot see its
/// pane: the tool call in flight, how long it has run and the last line it
/// printed, as in: in `shell` for 1m 31s, last output: "Compiling hrdr" —
/// followed by what it runs in the background (`background`, from
/// [`background_activity`]). `None` when it is doing neither.
///
/// When a round runs several calls at once, the newest is named and the rest
/// counted. Nothing here goes beyond the sub-agent's own transcript and
/// background rows, which show the same output in full.
pub(super) fn tool_activity(e: &AgentEntry, background: Option<&Vec<String>>) -> Option<String> {
    let mut parts = Vec::new();
    if e.running {
        let log = e
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let open = log.open_tools();
        if let Some(newest) = open.last() {
            let mut activity = format!(
                "in `{}` for {}",
                newest.name,
                crate::turn_loop::format_duration(newest.started.elapsed())
            );
            if let Some(line) = newest.last_output_line(LAST_OUTPUT_LINE_MAX_CHARS) {
                activity.push_str(&format!(", last output: {line:?}"));
            }
            match open.len() - 1 {
                0 => {}
                1 => activity.push_str(", and 1 other call"),
                others => activity.push_str(&format!(", and {others} other calls")),
            }
            parts.push(activity);
        }
    }
    parts.extend(background.into_iter().flatten().cloned());
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// What each sub-agent runs in the background, by entry key: every detached
/// `shell` command and every call an interrupt moved out of its turn that is
/// still running, with its id, label, how long it has run and its last output
/// line. A command that may wait on a lock is sent to the background, so this
/// is where a parent sees one that is stuck.
///
/// Read outside [`AgentRegistry::with`]: the lock order is `background_tasks`
/// before the registry, so the handles are cloned under the registry lock and
/// each is locked once that is released.
pub(super) fn background_activity(live: &AgentRegistry) -> HashMap<u64, Vec<String>> {
    let sources: Vec<(u64, Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>>)> = live.with(|entries| {
        entries
            .iter()
            .filter(|e| e.bg_id.is_some())
            .map(|e| (e.key, Arc::clone(&e.background_tasks)))
            .collect()
    });
    sources
        .into_iter()
        .filter_map(|(key, tasks)| {
            let tasks = tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let running: Vec<String> = tasks
                .iter()
                .filter(|t| {
                    matches!(
                        t.kind,
                        hrdr_tools::BackgroundKind::Command | hrdr_tools::BackgroundKind::Tool
                    ) && !t.done
                        && !t.cancelled
                })
                .map(describe_background)
                .collect();
            (!running.is_empty()).then_some((key, running))
        })
        .collect()
}

/// One running background row for [`background_activity`], as in:
/// background #12 "shell: cargo build" for 4m 2s, last output: "Blocking
/// waiting for file lock".
fn describe_background(task: &hrdr_tools::BackgroundTask) -> String {
    let mut activity = format!(
        "background #{} {:?}",
        task.id,
        registry::one_plain_line(&task.label)
    );
    if let Some(started) = task.started_at {
        activity.push_str(&format!(
            " for {}",
            crate::turn_loop::format_duration(started.elapsed())
        ));
    }
    if let Some(line) = registry::last_output_line(&task.log, LAST_OUTPUT_LINE_MAX_CHARS) {
        activity.push_str(&format!(", last output: {line:?}"));
    }
    activity
}
