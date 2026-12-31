//! Nurture: GitHub watch targets, event model, persisted watch state and the
//! `nurture_*` tools (`nurture_arm`, `nurture_poll`, `nurture_status`,
//! `nurture_ack`).
//!
//! Polling supports every target kind: `issue`, `pr`, `mine_prs` (pull requests
//! our login authored in a repository), `repo` (new issues and pull requests
//! through its filters) and `org` (each selected repository of an organisation,
//! discovered through a cached repo list). Expanded targets (`mine_prs`, `org`)
//! poll each child under the shared per-poll request budget and rate-limit
//! pause. `nurture_arm` runs the native poll loop as a background watch row,
//! reporting pending events as `WatchRun` rows and staying silent on quiet
//! ticks.
//!
//! The tools are registered on the session's main agent only — not jailed, and
//! not delegated sub-agents — because watches are session-scoped and a
//! sub-agent has no session watches of its own.

mod events;
mod gh;
mod org_cache;
mod poll;
mod poll_events;
mod poll_expand;
mod poll_issue;
mod poll_list;
mod poll_mine;
mod poll_org;
mod poll_pr;
mod state;
mod targets;
mod tools;
mod watcher;

#[cfg(test)]
mod tests;

pub(crate) use state::default_state_dir;
pub(crate) use targets::is_repo_name;
pub(crate) use tools::{
    NurtureAckTool,
    NurtureArmTool,
    NurturePollTool,
    NurtureStatusTool,
};
