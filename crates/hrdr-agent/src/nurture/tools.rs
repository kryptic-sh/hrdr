//! The one-shot `nurture` tools: `nurture_poll`, `nurture_status` and
//! `nurture_ack`.
//!
//! They share the `nurture` state under the user state directory and the saved
//! watch specs. `nurture_poll` returns the watch's pending unacknowledged
//! events as JSONL (one object per line), and returns an empty string when
//! there are none. Arming a watcher is not part of this tool set.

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
use super::poll::poll_watch;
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
         target). issue, pr and repo are polled; mine_prs and org are accepted and stored \
         but not polled yet (reported as a `nurture_status` note). Emits one JSON event \
         object per line (JSONL) for the watch's pending unacknowledged events with stable \
         ids; a quiet poll returns nothing. GitHub is reached through the user's `gh` login \
         inside the active sandbox; rate limits pause and transient failures stay quiet, \
         while authentication/scope errors fail clearly. Acknowledging events is \
         `nurture_ack`."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "watch_id": {
                    "type": "string",
                    "description": "Saved watch id (1-64 letters, digits, `-`, `_` or `.`)."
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
        let mut out = String::new();
        for event in &pending {
            out.push_str(&serde_json::to_string(event)?);
            out.push('\n');
        }
        Ok(out)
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
         the next `nurture_poll`."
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
                    "description": "Stable event ids from a `nurture_poll` report."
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
        validate_watch_id(&args.watch_id)?;
        let _lock = acquire_watch_lock(&state_dir, &args.watch_id, ctx.unix_style_paths)?;
        let mut state = load_watch(&state_dir, &args.watch_id)?.ok_or_else(|| {
            anyhow!(
                "no saved watch {:?}; call `nurture_poll` with targets to create one",
                args.watch_id
            )
        })?;
        let (acknowledged, not_pending) = state.ack(&args.event_ids);
        save_watch(&state_dir, &state)?;
        Ok(serde_json::to_string_pretty(&json!({
            "watch_id": args.watch_id,
            "acknowledged": acknowledged,
            "not_pending": not_pending,
            "pending_count": state.pending.len(),
            "pending_ids": pending_ids(&state),
        }))?)
    }
}
