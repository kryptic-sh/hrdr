//! What a delegated run saves of itself, beside its transcript.

use super::*;
use std::sync::PoisonError;
use std::sync::atomic::{
    AtomicU64,
    Ordering,
};

/// Where a delegated run's state is saved, and what names the run.
///
/// A run saves itself every time it settles, including a settle that is then
/// steered into another turn. What names it never changes and is captured here;
/// everything else is read from the agent at the save
/// (see [`Agent::run_state`]), so a `/model` since the spawn is in it. The state
/// written is the same [`crate::SessionState`] the session's own agent persists.
#[derive(Clone)]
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
    /// Shared by every copy of this run's snapshot, whose writes it orders.
    pub(super) writes: Arc<WriteOrder>,
}

/// Orders the writes of one run's state file. A write started on a blocking
/// thread goes on after its run is aborted, and must not land on top of a
/// newer one.
#[derive(Default)]
pub(super) struct WriteOrder {
    issued: AtomicU64,
    landed: Mutex<Landed>,
}

/// The newest write that landed.
#[derive(Default)]
struct Landed {
    /// Its generation.
    ticket: u64,
    /// The state it wrote, where the writer said.
    mark: Option<Mark>,
}

/// What tells one state of a run's agent from another, without serializing its
/// history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Mark {
    /// [`AgentHandle::version`].
    version: u64,
    /// What of the saved state changes without the agent being reached.
    shared: String,
}

impl Mark {
    /// The mark of the agent behind `handle`, with `agent` its lock.
    pub(super) fn of(handle: &AgentHandle, agent: &Agent, usage: &AgentUsage) -> Self {
        let todos = agent.ctx.todos.lock().unwrap_or_else(PoisonError::into_inner);
        let goal = agent.ctx.goal.lock().unwrap_or_else(PoisonError::into_inner);
        // Serializing these cannot fail; a failure would only compare equal
        // to another.
        let shared = serde_json::to_string(&(usage, &*todos, &*goal)).unwrap_or_default();
        Self {
            version: handle.version(),
            shared,
        }
    }
}

impl WriteOrder {
    /// The generation of a write, taken as its state is read from the agent.
    pub(super) fn ticket(&self) -> u64 {
        self.issued.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Run `write` unless a newer generation has already landed, holding the
    /// run's other writes off until it is done.
    ///
    /// # Errors
    ///
    /// The error of `write`.
    pub(super) fn write(&self, ticket: u64, write: impl FnOnce() -> Result<()>) -> Result<()> {
        let mut landed = self.landed.lock().unwrap_or_else(PoisonError::into_inner);
        if ticket < landed.ticket {
            return Ok(());
        }
        write()?;
        *landed = Landed { ticket, mark: None };
        Ok(())
    }

    /// Say that write `ticket` wrote the state `mark` names, unless a newer
    /// one has landed since.
    pub(super) fn wrote(&self, ticket: u64, mark: Mark) {
        let mut landed = self.landed.lock().unwrap_or_else(PoisonError::into_inner);
        if landed.ticket == ticket {
            landed.mark = Some(mark);
        }
    }

    /// Whether the newest write that landed wrote the state `mark` names.
    pub(super) fn holds(&self, mark: &Mark) -> bool {
        let landed = self.landed.lock().unwrap_or_else(PoisonError::into_inner);
        landed.mark.as_ref() == Some(mark)
    }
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
    pub(super) fn save(
        &self,
        ticket: u64,
        state: crate::SessionState,
        usage: AgentUsage,
    ) -> Result<()> {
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
        self.writes.write(ticket, || {
            crate::Session::new(state.persisted()).save_to_path(path, self.unix_style_paths)
        })
    }
}
