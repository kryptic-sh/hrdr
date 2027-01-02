//! Sub-agent delegation and background-task orchestration — extracted from
//! [`Agent`] into its own module to keep `lib.rs` manageable.
//!
//! Holds the `task*` tool family (spawn/list/output/steer/cancel/revive), the
//! background-handle registry and detached [`spawn_background`] path, the
//! sub-agent transcript plumbing, and the per-task config derivation
//! ([`subagent_base_config`], the model-ref overrides, agent-profile resolution).
//!
//! A sub-agent works in the working directory it was given — the parent's own
//! by default. There is no isolation and no hand-off: a write sub-agent's edits
//! are already there when it reports back, reviewable with `git diff` like any
//! other change.

use super::*;

mod activity;
mod attachments;
mod background;
mod cancel;
mod child_transcript;
mod peer_access;
mod profiles;
mod release;
mod reload;
mod restore;
mod slots;
mod snapshot;
mod steer;
mod task_config;
mod task_tool;
mod unload;
mod worker;
mod workspace_map;

use activity::{
    background_activity,
    required_id_arg,
    running_tasks_hint,
    tool_activity,
};
#[cfg(test)]
use attachments::attachments_arg_against;
use attachments::{
    attachments_arg,
    attachments_schema,
};
#[cfg(test)]
pub(crate) use background::{
    BACKGROUND_REPORT_MAX_BYTES,
    WRITE_HANDBACK_NOTE,
};
pub(crate) use background::{
    BackgroundStop,
    BgHandles,
    bg_handles,
};
#[cfg(test)]
use background::{
    TASK_CANCEL_HANDLE_LOCK_ATTEMPT,
    TaskCancelHandleLockAttempt,
};
use background::{
    lock_task_handles,
    publish_background_report,
    register_background_task,
    settled_report_text,
};
pub(crate) use cancel::TaskCancelTool;
#[cfg(test)]
use cancel::mark_cancelled_unless_owed;
pub(crate) use child_transcript::ChildDirCell;
#[cfg(test)]
use child_transcript::child_transcript_id;
use child_transcript::{
    mint_subagent_run,
    resolve_child_dir,
};
pub(crate) use peer_access::TaskPeerAccessTool;
use peer_access::register_subagent_peer_tools;
#[cfg(test)]
pub(crate) use profiles::REVIEWER_PROMPT;
pub use profiles::{
    builtin_subagent_profiles,
    resolve_agent_profiles,
    resolve_main_agent_profile,
};
pub(crate) use release::TaskReleaseTool;
pub(crate) use reload::{
    JailDirs,
    Reload,
};
pub use restore::rebuild_restored_agent;
use slots::acquire_waiting;
pub(crate) use slots::{
    SlotRefusal,
    SlotTree,
    SubagentSlot,
    SubagentSlots,
    slot_tree,
};
use snapshot::RunSnapshot;
pub(crate) use steer::send_subagent_instruction;
pub use task_config::config_for_agent_profile;
#[cfg(test)]
pub(crate) use task_config::named_spec_ref;
pub(crate) use task_config::{
    apply_model_ref,
    apply_task_overrides,
    child_context_window,
    strict_spec_ref,
    subagent_base_config,
};
pub(crate) use task_tool::SubagentTool;
#[cfg(test)]
use task_tool::resolve_subagent_cwd;
pub use unload::Residency;
#[cfg(test)]
pub(crate) use unload::Unload;
#[cfg(test)]
pub(crate) use worker::PANIC_FOR_TEST;
#[cfg(test)]
use worker::SPAWN_REFUSED;
use worker::{
    WorkerStart,
    spawn_background,
    spawn_retained_worker,
};
#[cfg(test)]
pub(crate) use workspace_map::WORKSPACE_MAP_MAX;
pub(crate) use workspace_map::workspace_map;

#[cfg(test)]
mod tests {
    use super::*;

    /// What the model may hand a sub-agent: the `attachments` argument on `task`
    /// and `session_message`, and every way it can be refused.
    mod attachment_tests;
    mod background_publication_tests;
    mod background_work_tests;
    mod child_transcript_tests;
    mod profiles_tests;
    /// [`ModelSpec::ProviderOnly`] — a provider named with no model — and the TWO
    /// policies that answer it. They must never be merged.
    mod provider_only_policy_tests;
    mod recorded_default_tests;
    mod reload_tests;
    /// The cap must bound a steered continuation, not just a fresh spawn: the
    /// retained run hands its slot back at the settle, so the one it runs its next
    /// turn under has to be waited for — otherwise a resumed writer runs beside a
    /// newly spawned one.
    mod retained_slot_tests;
    /// The durable pointer a spawned run leaves behind: what the session file carries
    /// so a resumed one can find the transcript after the process that ran it is gone.
    mod run_pointer_tests;
    /// The `cwd` argument's containment rules — the boundary a `task` call is allowed
    /// to ask for, and the ones it is not.
    mod scoped_cwd_tests;
    mod slots_tests;
    mod snapshot_tests;
    mod sub_agent_commands_tests;
    mod task_config_tests;
    mod workspace_map_tests;
}
