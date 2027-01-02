//! What a delegated run was set up with, beyond what any conversation saves.

use serde::{
    Deserialize,
    Serialize,
};

/// The settings of a sub-agent's run that its history does not hold, saved so a
/// reload sends the same requests. A session's own agent takes these from the
/// config and the command line, so only a run writes them. No credential and no
/// header belongs here: a reload resolves those from the config again.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RunState {
    pub effort: Option<String>,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub seed: Option<i64>,
    pub stop: Vec<String>,
    pub max_tokens: Option<u32>,
    pub stream_usage: bool,
    pub max_steps: usize,
    /// The window the run was working against, when it knew one.
    pub context_window: Option<u32>,
    /// The profile's persona prompt, for a later rebuild of the system prompt.
    pub agent_prompt: Option<String>,
    pub prompt_cache_key: String,
    /// False once the endpoint refused the key and nothing has set it again.
    pub sends_prompt_cache_key: bool,
    /// The gateway conversation id.
    pub session_id: String,
    /// Where the cache-stable prefix of the saved system prompt ends.
    pub system_cache_split: Option<usize>,
    /// The request parameters the endpoint refused, by their config names.
    pub unsupported_params: Vec<String>,
}
