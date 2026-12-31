//! The `nurture` tools: `nurture_arm`, `nurture_poll`, `nurture_status` and
//! `nurture_ack`.
//!
//! They share the `nurture` state under the user state directory and the saved
//! watch specs. `nurture_arm` creates/updates a spec, makes its first poll and
//! starts the armed native watcher as a background watch row; `nurture_poll`
//! polls a saved watch once and returns its pending unacknowledged events as
//! JSONL (one object per line), empty when there are none.

use std::path::{
    Path,
    PathBuf,
};
use std::sync::Arc;

use anyhow::{
    Result,
    anyhow,
    bail,
};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{
    Value,
    json,
};

use hrdr_tools::ToolContext;

use super::gh::{
    GhRunner,
    SandboxedGhRunner,
};
use super::poll::{
    events_jsonl,
    poll_watch,
    poll_watch_locked,
};
use super::state::{
    WatchState,
    acquire_watch_lock,
    list_watches,
    load_watch,
    lock_holder,
    save_watch,
    validate_watch_id,
};
use super::targets::NurtureTarget;
use super::watcher::{
    STOPPING_WAIT,
    armed_state,
    start_native_watcher,
};

/// The state root for a tool call: the context's configured dir, else the
/// default under the user state directory.
fn state_dir(ctx: &ToolContext) -> Result<PathBuf> {
    ctx.nurture_state_dir
        .clone()
        .or_else(super::state::default_state_dir)
        .ok_or_else(|| {
            anyhow!(
                "cannot locate the user state directory for nurture watches; \
                 HOME/XDG_STATE_HOME is unset"
            )
        })
}

fn pending_ids(state: &WatchState) -> Vec<&str> {
    state
        .pending
        .iter()
        .map(|event| event.id.as_str())
        .collect()
}

fn watch_status_json(state: &WatchState, state_dir: &Path) -> Value {
    let holder = lock_holder(state_dir, &state.watch_id).map(|holder| {
        json!({
            "pid": holder.pid,
            "acquired_at": holder.acquired_at,
        })
    });
    json!({
        "watch_id": state.watch_id,
        "targets": state.targets.iter().map(NurtureTarget::to_value).collect::<Vec<_>>(),
        "viewer_login": state.viewer_login,
        "last_poll_at": state.last_poll_at,
        "last_success_at": state.last_success_at,
        "last_error": state.last_error,
        "notes": state.notes,
        "pending_count": state.pending.len(),
        "pending_ids": pending_ids(state),
        "cursors": &state.targets_state,
        "rate_limit": &state.rate_limit,
        "lock_holder": holder,
    })
}

/// Check whether this process has an armed (or still-stopping) watcher for
/// `watch_id`. A live watcher refuses arming and one-shot polling; a stopping
/// one is waited out briefly so an immediate re-arm after `agent_cancel` works.
async fn wait_armed_released(
    ctx: &ToolContext,
    state_dir: &Path,
    watch_id: &str,
    for_poll: bool,
) -> Result<()> {
    let Some(armed) = armed_state(state_dir, watch_id) else {
        return Ok(());
    };
    let id = armed.row_id();
    let row_active = ctx
        .background_tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .any(|t| t.id == id && !t.cancelled);
    if armed.is_live() && row_active {
        if for_poll {
            bail!(
                "nurture watch {watch_id:?} is armed in this session as background watch #{id}; \
                 it polls on its own — acknowledge its events with `nurture_ack` or stop it \
                 with `agent_cancel {id}` before polling by hand"
            );
        }
        let holder = lock_holder(state_dir, watch_id)
            .map(|holder| holder.pid)
            .unwrap_or_else(std::process::id);
        bail!(
            "nurture watch {watch_id:?} is already armed in this session as background watch \
             #{id} (lock held by live process {holder}); stop it with `agent_cancel {id}` \
             before arming it again"
        );
    }
    if armed.wait_lock_released(STOPPING_WAIT).await {
        return Ok(());
    }
    bail!(
        "nurture watch {watch_id:?} is still stopping as background watch #{id}; try again \
         once `agent_cancel {id}` has released it"
    )
}

/// Create or update a saved watch spec and arm its native watcher
/// (`nurture_arm`).
pub(crate) struct NurtureArmTool {
    runner: Arc<dyn GhRunner>,
}

impl NurtureArmTool {
    /// The tool the agent registers: polls through the sandboxed `gh` runner.
    pub(crate) fn new() -> Self {
        Self {
            runner: Arc::new(SandboxedGhRunner::default()),
        }
    }

    /// An arm tool backed by a supplied runner (tests use a fake).
    #[cfg(test)]
    pub(crate) fn with_runner(runner: Arc<dyn GhRunner>) -> Self {
        Self { runner }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArmArgs {
    watch_id: String,
    #[serde(default)]
    targets: Option<Vec<NurtureTarget>>,
}

#[async_trait]
impl hrdr_tools::Tool for NurtureArmTool {
    fn name(&self) -> &'static str {
        "nurture_arm"
    }

    fn description(&self) -> &'static str {
        "Create or update a saved GitHub watch spec (`watch_id`, `targets`) and arm its native \
         watcher: one background poll loop that watches the spec on the configured \
         `nurture.poll_interval_secs` (with jitter) and reports pending unacknowledged events as \
         a `WatchRun` report whose body is JSONL (one JSON event per line) followed by the shared \
         still-listening footline, waking you like a repeating watch. Returns the watch's \
         `background_task_id`; stop it with `agent_cancel <background_task_id>`, which keeps the \
         saved spec, cursors and pending events. Quiet ticks report nothing and do not wake. One \
         live watcher per watch (a per-watch lock; re-arming refuses and names the live holder), \
         and `nurture_poll` refuses while this session has the watch armed. Events stay pending \
         until `nurture_ack`; unacknowledged events are re-emitted by a later `nurture_arm`, \
         `nurture_poll` or armed run. Re-arming immediately after `agent_cancel` waits briefly \
         for the stopped watcher to release its lock. Requires an interactive main agent woken \
         by background reports — refused under `no_watches`/`no_background` and for headless \
         `hrdr run`/`mcp`/`acp`, which use one-shot `nurture_poll` instead. Targets are objects \
         with `kind`: issue, pr, mine_prs (pull requests our login authored in a repo, watched \
         for reviews, comments, CI and mergeability from others), repo (new issues/PRs through \
         its kind/author/label/state filters) or org (each selected repository of an org, from a \
         cached repo list). Every kind is polled; one poll shares a request budget across all its \
         targets and expanded repositories or pull requests. Fails clearly when `gh` is missing or \
         not authenticated, the lock is held, targets are invalid, or background work is stopped. \
         GitHub is reached through the user's `gh` login inside the active sandbox."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "watch_id": {
                    "type": "string",
                    "description": "Saved watch id (1-64 letters, digits, `-`, `_` or `.`, starting with a letter or digit)."
                },
                "targets": {
                    "type": "array",
                    "description": "Targets to create or replace on the watch; omit to arm the saved spec as it is.",
                    "items": {"type": "object"}
                }
            },
            "required": ["watch_id"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        hrdr_tools::check_narrowing("nurture_arm", &Value::Null, &ctx.narrowing)?;
        hrdr_tools::require_woken_for_nurture_arm(ctx.after_turn_end)?;
        let args: ArmArgs = hrdr_tools::tool_args("nurture_arm", args)?;
        let state_dir = state_dir(ctx)?;
        validate_watch_id(&args.watch_id)?;
        if ctx.background_gate.is_closed() {
            bail!(
                "background tasks for this session are stopped; cannot arm nurture watch {:?}",
                args.watch_id
            );
        }
        wait_armed_released(ctx, &state_dir, &args.watch_id, false).await?;
        let lock = {
            let state_dir = state_dir.clone();
            let watch_id = args.watch_id.clone();
            let unix_style_paths = ctx.unix_style_paths;
            tokio::task::spawn_blocking(move || {
                acquire_watch_lock(&state_dir, &watch_id, unix_style_paths)
            })
            .await
            .map_err(|err| anyhow!("locking nurture watch {:?}: {err}", args.watch_id))?
        }?;
        let pending = poll_watch_locked(
            self.runner.as_ref(),
            ctx,
            &state_dir,
            &args.watch_id,
            args.targets,
            hrdr_tools::unix_now(),
        )
        .await?;
        let pending_ids: Vec<String> = pending.iter().map(|event| event.id.clone()).collect();
        let id = start_native_watcher(
            ctx,
            state_dir,
            args.watch_id.clone(),
            lock,
            Arc::clone(&self.runner),
            pending,
        )?;
        Ok(serde_json::to_string_pretty(&json!({
            "watch_id": args.watch_id,
            "armed": true,
            "background_task_id": id,
            "poll_interval_secs": ctx.nurture.poll_interval_secs,
            "pending_count": pending_ids.len(),
            "pending_ids": pending_ids,
            "cancel_with": format!("agent_cancel {id}"),
        }))?)
    }
}

/// One-shot poll of a saved watch spec (`nurture_poll`).
pub(crate) struct NurturePollTool {
    runner: Arc<dyn GhRunner>,
}

impl NurturePollTool {
    /// The tool the agent registers: polls through the sandboxed `gh` runner.
    pub(crate) fn new() -> Self {
        Self {
            runner: Arc::new(SandboxedGhRunner::default()),
        }
    }

    /// A poll tool backed by a supplied runner (tests use a fake).
    #[cfg(test)]
    pub(crate) fn with_runner(runner: Arc<dyn GhRunner>) -> Self {
        Self { runner }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PollArgs {
    watch_id: String,
    #[serde(default)]
    targets: Option<Vec<NurtureTarget>>,
}

#[async_trait]
impl hrdr_tools::Tool for NurturePollTool {
    fn name(&self) -> &'static str {
        "nurture_poll"
    }

    fn description(&self) -> &'static str {
        "One-shot poll of a saved GitHub watch spec (`watch_id`), updating its \
         cursors and pending journal in hrdr's nurture state. Pass `targets` to create the \
         watch or replace its targets; each target is an object with `kind`: issue, pr, \
         mine_prs, repo or org (`{\"kind\":\"issue\",\"repo\":\"owner/name\",\"number\":123}`, \
         `{\"kind\":\"pr\",...}`, `{\"kind\":\"mine_prs\",\"repo\":\"owner/name\"}`, repo \
         filters `include_issues`/`include_prs`/`authors`/`labels`/`state`, or an `org` \
         target with `include_repos`/`exclude_repos`/`include_archived`/`include_forks`/\
         `max_repos`). Every kind is polled; `mine_prs` watches our authored pull requests for \
         reviews, comments, CI and mergeability from others, and `org` expands its repositories \
         from a cached repo list (refreshed per `nurture.org_repo_cache_refresh_secs`). Emits one JSON event \
         object per line (JSONL) for the watch's pending unacknowledged events with stable \
         ids; a quiet poll returns nothing. GitHub is reached through the user's `gh` login \
         inside the active sandbox; rate limits pause and transient failures stay quiet, \
         while authentication/scope errors fail clearly. While this session has the watch \
         armed, `nurture_poll` refuses and names the armed background watch id; use \
         `nurture_ack` or `agent_cancel <id>` instead. Acknowledging events is \
         `nurture_ack`; for a background watcher that wakes you when events arrive, use \
         `nurture_arm` instead of polling by hand."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "watch_id": {
                    "type": "string",
                    "description": "Saved watch id (1-64 letters, digits, `-`, `_` or `.`, starting with a letter or digit)."
                },
                "targets": {
                    "type": "array",
                    "description": "Targets to create or replace on the watch; omit to poll the saved spec.",
                    "items": {"type": "object"}
                }
            },
            "required": ["watch_id"],
            "additionalProperties": false
        })
    }

    fn repeatable(&self) -> bool {
        // Polling the same watch again is how new events arrive.
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        let args: PollArgs = hrdr_tools::tool_args("nurture_poll", args)?;
        let state_dir = state_dir(ctx)?;
        wait_armed_released(ctx, &state_dir, &args.watch_id, true).await?;
        let pending = poll_watch(
            self.runner.as_ref(),
            ctx,
            &state_dir,
            &args.watch_id,
            args.targets,
            hrdr_tools::unix_now(),
        )
        .await?;
        if pending.is_empty() {
            return Ok(String::new());
        }
        events_jsonl(&pending)
    }
}

/// Saved watch status (`nurture_status`).
pub(crate) struct NurtureStatusTool;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusArgs {
    #[serde(default)]
    watch_id: Option<String>,
}

#[async_trait]
impl hrdr_tools::Tool for NurtureStatusTool {
    fn name(&self) -> &'static str {
        "nurture_status"
    }

    fn description(&self) -> &'static str {
        "Show saved nurture GitHub watches: targets, last poll, per-target cursors/ETags, \
         pending event count and ids, last error, status notes, rate-limit state and current \
         live lock holder. With `watch_id` shows that watch; without it lists every saved \
         watch. Readable even while another session holds a watch's lock."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "watch_id": {
                    "type": "string",
                    "description": "Watch id to inspect; omit to list every saved watch."
                }
            },
            "additionalProperties": false
        })
    }

    fn read_only(&self) -> bool {
        true
    }

    fn repeatable(&self) -> bool {
        // Status changes between calls as polls advance.
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        let args: StatusArgs = hrdr_tools::tool_args("nurture_status", args)?;
        let state_dir = state_dir(ctx)?;
        let watches = match args.watch_id.as_deref() {
            Some(watch_id) => {
                validate_watch_id(watch_id)?;
                let state = load_watch(&state_dir, watch_id)?.ok_or_else(|| {
                    anyhow!("no saved watch {watch_id:?}; call `nurture_poll` with targets to create one")
                })?;
                vec![state]
            }
            None => list_watches(&state_dir)?,
        };
        let rows: Vec<Value> = watches
            .iter()
            .map(|state| watch_status_json(state, &state_dir))
            .collect();
        Ok(serde_json::to_string_pretty(&json!({"watches": rows}))?)
    }
}

/// Acknowledge delivered events (`nurture_ack`).
pub(crate) struct NurtureAckTool;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AckArgs {
    watch_id: String,
    event_ids: Vec<String>,
}

#[async_trait]
impl hrdr_tools::Tool for NurtureAckTool {
    fn name(&self) -> &'static str {
        "nurture_ack"
    }

    fn description(&self) -> &'static str {
        "Acknowledge delivered nurture event ids so the watch's pending journal drops them. \
         Ids that are not pending are reported as `not_pending`; acknowledging is idempotent. \
         The state advances only through the journal, so an unacked event is re-emitted by \
         the next `nurture_poll` or armed run."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "watch_id": {
                    "type": "string",
                    "description": "Saved watch id the events belong to."
                },
                "event_ids": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Stable event ids from a `nurture_poll` or armed watch report."
                }
            },
            "required": ["watch_id", "event_ids"],
            "additionalProperties": false
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        let args: AckArgs = hrdr_tools::tool_args("nurture_ack", args)?;
        if args.event_ids.is_empty() {
            bail!("nurture_ack needs at least one event id in `event_ids`");
        }
        if args.event_ids.iter().any(|id| id.trim().is_empty()) {
            bail!("nurture_ack `event_ids` entries must be non-empty strings");
        }
        let state_dir = state_dir(ctx)?;
        let (acknowledged, not_pending, state) = ack_watch(
            &state_dir,
            &args.watch_id,
            &args.event_ids,
            ctx.unix_style_paths,
        )
        .await?;
        Ok(serde_json::to_string_pretty(&json!({
            "watch_id": args.watch_id,
            "acknowledged": acknowledged,
            "not_pending": not_pending,
            "pending_count": state.pending.len(),
            "pending_ids": pending_ids(&state),
        }))?)
    }
}

/// Acknowledge `event_ids` on `watch_id`, coordinating with a live armed
/// watcher in this process instead of taking the file lock it holds.
async fn ack_watch(
    state_dir: &Path,
    watch_id: &str,
    event_ids: &[String],
    unix_style_paths: bool,
) -> Result<(Vec<String>, Vec<String>, WatchState)> {
    validate_watch_id(watch_id)?;
    if let Some(armed) = armed_state(state_dir, watch_id)
        && let Some(_guard) = armed.lock_live().await
    {
        return ack_locked(state_dir, watch_id, event_ids);
    }
    let _lock = acquire_watch_lock(state_dir, watch_id, unix_style_paths)?;
    ack_locked(state_dir, watch_id, event_ids)
}

fn ack_locked(
    state_dir: &Path,
    watch_id: &str,
    event_ids: &[String],
) -> Result<(Vec<String>, Vec<String>, WatchState)> {
    let mut state = load_watch(state_dir, watch_id)?.ok_or_else(|| {
        anyhow!("no saved watch {watch_id:?}; call `nurture_poll` with targets to create one")
    })?;
    let (acknowledged, not_pending) = state.ack(event_ids);
    save_watch(state_dir, &state)?;
    Ok((acknowledged, not_pending, state))
}
