//! What a delegated run saves of itself, beside its transcript.

use super::*;

/// Where a delegated run's state is snapshotted, and everything about the run
/// that never changes once it is spawned.
///
/// A run saves itself every time it settles — including a settle that is then
/// steered into another turn; the identity is captured up front so the save
/// describes the run as it was spawned, rather than six separately captured
/// locals. Nothing here is delegation-specific except the destination: the state
/// written is the same [`crate::SessionState`] the session's own agent persists.
pub(super) struct RunSnapshot {
    /// `<stem>.json`, beside the run's transcript. `None` when there is no
    /// transcript dir to write into (best-effort, the rule the jsonl follows).
    ///
    /// **Nothing loads this today.** It was written for `task_revive`, which is
    /// gone — a run that went wrong is exactly a run whose context holds the wrong
    /// reasoning, so re-briefing beats resuming. It is kept because it is the only
    /// durable copy of a sub-agent's *model-facing* messages (the jsonl holds the
    /// display fold, and cannot reconstruct signed thinking blocks), which is worth
    /// having if anything ever needs to reconstruct a run. It is written at a
    /// settle, not per committed round (which cost a deep copy of the history and
    /// two fsyncs every tool round for a file nothing reads), so the on-disk copy
    /// is what a steered turn would continue from. A crash mid-run loses it; the
    /// jsonl transcript survives. Do not assume a reader exists.
    pub(super) path: Option<PathBuf>,
    pub(super) name: String,
    pub(super) read_only: bool,
    pub(super) model: crate::ModelRef,
    pub(super) base_url: String,
    pub(super) cwd: String,
    pub(super) unix_style_paths: bool,
}

impl RunSnapshot {
    /// Write the agent's state beside its transcript.
    ///
    /// The snapshot carries the model-facing `messages` (which the jsonl does not
    /// hold) plus metadata; `transcript` is left EMPTY on purpose — it is the
    /// sibling jsonl, folded back by `read_transcript` on load — so a round never
    /// re-serializes the whole transcript it just appended one line to.
    ///
    /// # Errors
    ///
    /// When the file cannot be written or would be too large to load. The run
    /// goes on either way; the caller says so on it. With no path there is
    /// nothing to save and nothing to report.
    pub(super) fn save(&self, messages: Vec<ChatMessage>, usage: AgentUsage) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let state = crate::SessionState {
            name: self.name.clone(),
            named_by_user: false,
            read_only: self.read_only,
            model: self.model.clone(),
            base_url: self.base_url.clone(),
            cwd: self.cwd.clone(),
            messages,
            transcript: Vec::new(),
            usage,
            todos: Vec::new(),
            ..Default::default()
        };
        crate::Session::new(state.persisted()).save_to_path(path, self.unix_style_paths)
    }
}
