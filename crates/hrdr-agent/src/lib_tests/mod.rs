use super::*;
use crate::mock_server::assistant_with_calls;
use crate::model_ref::{
    r,
    spec,
};
use futures_util::FutureExt;
use hrdr_tools::Tool;

/// The memory tools `Agent::new` registers when memory is on.
const MEMORY_TOOLS: [&str; 5] = [
    "memory_view",
    "memory_write",
    "memory_edit",
    "memory_delete",
    "memory_search",
];

fn system_prompt(agent: &Agent) -> String {
    agent.messages()[0].content.clone().unwrap_or_default()
}

/// The one-key identity: what a config, an env var, a flag, a profile and a `task`
/// argument all name now — and what the old two-key form is refused with.
mod one_key_identity_tests;

mod ask_tests;
mod background;
mod config;
mod identity;
mod jail_part_b;
mod mcp_notice;
mod mcp_tool_errors;
mod messages;
mod prompt;
mod rebirth_tests;
mod retire;
mod sandbox;
mod tools;
