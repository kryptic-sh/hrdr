//! Where a registry entry's agent is.

use crate::AgentHandle;

/// Where the agent behind a registry entry is.
#[derive(Clone)]
pub enum AgentState {
    /// In memory.
    Loaded(AgentHandle),
    /// Not in memory: the entry has let its agent go.
    Unloaded,
    /// A run restored from a saved session that no agent could be built for:
    /// history to read, with nothing to drive.
    ViewOnly,
}

impl AgentState {
    /// The agent, when it is in memory.
    pub fn loaded(&self) -> Option<&AgentHandle> {
        match self {
            Self::Loaded(agent) => Some(agent),
            Self::Unloaded | Self::ViewOnly => None,
        }
    }
}
