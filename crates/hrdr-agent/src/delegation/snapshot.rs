//! What a delegated run saves of itself, beside its transcript.

use super::*;

/// Where a delegated run's state is saved, and what names the run.
///
/// A run saves itself every time it settles, including a settle that is then
/// steered into another turn. What names it never changes and is captured here;
/// everything else is read from the agent at the save
/// (see [`Agent::run_state`]), so a `/model` since the spawn is in it. The state
/// written is the same [`crate::SessionState`] the session's own agent persists.
pub(super) struct RunSnapshot {
    /// `<stem>.json`, beside the run's transcript. `None` when there is no
    /// transcript dir to write into (best-effort, the rule the jsonl follows).
    ///
    /// It is the only durable copy of a sub-agent's *model-facing* messages and
    /// settings: a resume rebuilds the run from it. It is written at a settle,
    /// not per committed round (which cost a deep copy of the history and two
    /// fsyncs every tool round), so a crash mid-run loses that stretch; the
    /// jsonl transcript survives.
    pub(super) path: Option<PathBuf>,
    pub(super) name: String,
    pub(super) profile: Option<String>,
    pub(super) cwd: String,
    pub(super) unix_style_paths: bool,
}

impl RunSnapshot {
    /// Write the agent's `state` beside its transcript, under the run's name.
    ///
    /// `transcript` is left EMPTY on purpose: it is the sibling jsonl, folded
    /// back by `read_transcript` on load, so a save never re-serializes the
    /// whole transcript it just appended one line to.
    ///
    /// # Errors
    ///
    /// When the file cannot be written or would be too large to load. The run
    /// goes on either way; the caller says so on it. With no path there is
    /// nothing to save and nothing to report.
    pub(super) fn save(&self, state: crate::SessionState, usage: AgentUsage) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let state = crate::SessionState {
            name: self.name.clone(),
            profile: self.profile.clone(),
            cwd: self.cwd.clone(),
            usage,
            ..state
        };
        crate::Session::new(state.persisted()).save_to_path(path, self.unix_style_paths)
    }
}
