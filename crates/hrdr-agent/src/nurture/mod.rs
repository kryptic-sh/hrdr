//! Nurture: GitHub watch targets, event model, persisted watch state and the
//! one-shot `nurture_*` tools (`nurture_poll`, `nurture_status`,
//! `nurture_ack`).
//!
//! Polling supports `issue`, `pr` and `repo` targets. `mine_prs` and `org`
//! targets are parsed, stored and reported, but are not polled yet and are
//! surfaced as status notes rather than aborting other targets. Arming a
//! native watcher is not part of this tool set yet.
//!
//! The tools are registered on the session's main agent only — not jailed, and
//! not delegated sub-agents — because watches are session-scoped and a
//! sub-agent has no session watches of its own.

mod events;
mod gh;
mod poll;
mod poll_events;
mod poll_issue;
mod poll_list;
mod poll_pr;
mod state;
mod targets;
mod tools;

#[cfg(test)]
mod tests;

pub(crate) use state::default_state_dir;
pub(crate) use targets::is_repo_name;
pub(crate) use tools::{
    NurtureAckTool,
    NurturePollTool,
    NurtureStatusTool,
};
