//! One entry in the registry: what is kept about an agent, a run restored from
//! a saved session among them, and whether it may be dropped.

use std::sync::{
    Arc,
    Mutex,
};

#[cfg(doc)]
use super::AgentRegistry;
use super::{
    EventLog,
    MAIN_KEY,
    Retention,
};
use crate::{
    AgentHandle,
    Mailbox,
};

/// A sub-agent run that came back from a saved session: the durable record it was
/// spawned with, and the transcript it was showing when the process ended.
///
/// Shared behind an `Arc` between the registry entry and the pane displaying it, so
/// the pane's per-frame diff is a pointer comparison and the history is installed
/// once rather than rebuilt (or re-cloned) every frame.
pub struct RestoredRun {
    /// The persisted pointer and scope, exactly as recorded at spawn.
    pub record: crate::PersistedSubagentRun,
    /// What the run's saved state folded to: its messages' display transcript, or
    /// the one line that says the transcript is gone.
    pub history: Vec<crate::Entry>,
    /// Why rebuilding this run into a live steerable `Agent` failed closed, when
    /// it stayed view-only. `None` for a run that rebuilt cleanly or was
    /// registered directly as view-only history without attempting a rebuild.
    pub rebuild_error: Option<String>,
}

/// One agent the frontend can address — the session's own, or a delegated one.
///
/// Deliberately not `Debug`: it holds an `Agent`, whose config carries an API
/// key.
pub struct AgentEntry {
    /// Frontend-facing identity, unique across every agent in the session.
    pub key: u64,
    /// The background run id (`task#N`) the model sees, when this is a background
    /// run. `None` otherwise — a blocking or session agent the model never names.
    pub bg_id: Option<u64>,
    /// The `task` tool call that spawned it, when there was one.
    pub tool_id: Option<String>,
    pub label: String,
    /// The agent profile this agent runs as, when one was chosen: the `agent`
    /// profile a `task` call named. `None` for the session's own agent (its
    /// row's type is the launch's, on [`crate::Pane::profile`]), the plain
    /// sub-agent, and a run restored from a session saved before profiles were
    /// recorded.
    pub profile: Option<String>,
    pub model: String,
    /// Provider this sub-agent runs on, when it names one. Shown on the parent's
    /// `task` block, which reports *what was delegated to* rather than replaying
    /// the sub-agent's output.
    pub provider: Option<String>,
    /// Endpoint it is talking to — it need not be the parent's (a sub-agent can
    /// be delegated to a different provider entirely).
    pub base_url: String,
    /// Reasoning effort in force for *this* agent.
    pub effort: Option<String>,
    /// Whether this agent compacts itself when its context fills, and the buffer it
    /// keeps below the window. Both are per-agent — a sub-agent on a small local
    /// model has its own — and they set where its context gauge turns red.
    pub auto_compact: bool,
    pub compaction_reserved: u32,
    /// The token count this agent would actually compact at, resolved from its
    /// own policy (configured size, window, reserve and floor) — the threshold
    /// its context gauge turns red at. `None` when it cannot decide: an unset
    /// size with an unknown window, or a share whose window is not known yet.
    /// The `auto_compact` toggle is applied by whoever draws the gauge, not here.
    pub auto_compact_at: Option<u32>,
    /// The filesystem confinement this agent's tools enforce — what a frontend
    /// shows as the sandbox badge on the status bar. Set once from the agent's
    /// policy at registration; it is fixed for the agent's lifetime.
    pub sandbox: hrdr_tools::SandboxMode,
    /// This agent's TODO list — the live one its todo tools write. Every agent
    /// has its own; a frontend showing this agent shows *its* list.
    pub todos: Arc<Mutex<Vec<hrdr_tools::TodoItem>>>,
    /// This agent's goal — the live one its goal tools write.
    pub goal: Arc<Mutex<Option<hrdr_tools::Goal>>>,
    /// This agent's background task registry — the live one its `shell` tool
    /// writes detached commands into. Every agent owns delivery and retention of
    /// its own rows; exposing the handle here lets frontends observe background
    /// commands session-wide without holding the registry lock while rendering.
    pub background_tasks: Arc<Mutex<Vec<hrdr_tools::BackgroundTask>>>,
    /// Its own token/cost counters, folded from every call it makes — by
    /// [`AgentRegistry::send_prompt`] for a turn the user drove, and by the `task`
    /// tool for the delegated run. A frontend showing this agent reads its usage
    /// from here; nothing has to be watching for the figures to be right.
    pub usage: crate::AgentUsage,
    /// **Everything this agent has emitted**, in order — the record a frontend
    /// replays to build its transcript ([`AgentRegistry::events_since`]).
    ///
    /// The agent keeps it itself because it is the agent's own history, and
    /// because the alternative does not work: a *background* sub-agent's `task`
    /// call returns the moment it is spawned, so there is no live tool call left
    /// to stream its output through — it emitted nothing to a frontend at all, and
    /// its pane stayed empty however long it worked. A blocking one streamed only
    /// flattened text through its parent's call, so its tool calls rendered as
    /// prose. Recording the events themselves fixes both, and means a frontend
    /// that attaches late still sees the whole run.
    ///
    /// The exception is a host without panes (`hrdr run`, `hrdr mcp`, ACP):
    /// nothing replays this there, so each event is dropped once recorded and
    /// only the cursor goes on counting.
    pub events: EventLog,
    /// This agent's canonical-event counter, shared with the agent itself and
    /// every out-of-band producer, so one sequence covers the agent's whole log.
    pub stamp: Arc<crate::StampSource>,
    /// Whether the model's thinking stream is open — the last recorded event
    /// was a `Reasoning` delta. A notice (or another aside, such as a parked
    /// call's `ToolEnd`) arriving while it is open is deferred (see
    /// [`AgentEntry::pending_notices`]) so the thinking block is never split
    /// into two running halves.
    pub reasoning_open: bool,
    /// Notices and other asides that arrived while the thinking stream was
    /// open, in order.
    /// Written to the event log and the durable transcript together, just
    /// before whatever event closes the stream, so the record reads
    /// `[reasoning][notice][closing]` and the fold shows one complete thought
    /// with the notice below it.
    pub pending_notices: Vec<crate::StampedEvent>,
    /// The clock on its current turn: how long the model has worked, its
    /// throughput, whether it is inferring or waiting on a tool. Every agent has
    /// turns, so every agent has one — a frontend showing this agent shows *its*
    /// loader, not the main agent's.
    pub turn: crate::TurnStats,
    /// The agent itself, retained so a frontend can drive a further turn on it
    /// once its delegated task has landed.
    ///
    /// `None` for a run **restored** from a saved session ([`AgentEntry::restored`]):
    /// nothing builds an `Agent` for it until slice 2 rebuilds one from the scope
    /// that run was spawned with. A restored entry that held a default-built agent
    /// would carry the full write-capable tool set a read-only run never had — the
    /// tool set is decided at construction, so "we only hold it, never run it" is
    /// not a guarantee, and the run is view-only until the scope can be rebuilt
    /// exactly.
    pub agent: Option<AgentHandle>,
    /// The mailbox its `run` is draining. Push here to inject a message into the
    /// turn already in flight.
    pub mailbox: Arc<Mailbox>,
    /// A turn is in flight on this agent (a delegated task, or one the user drove
    /// from its view).
    pub running: bool,
    /// It is summarizing its own context — a `/compact`, or a self-compaction it
    /// decided on when its window filled. The agent sets this: it is the one that
    /// knows, and a sub-agent compacting itself on a small local model is exactly as
    /// worth showing as the main agent doing it.
    pub compacting: bool,
    /// Its delegated task has finished.
    pub done: bool,
    /// Its result has reached the main agent (a blocking tool result, or a
    /// delivered background answer). Until then it is owed and must be kept.
    pub delivered: bool,
    /// A frontend is displaying it, so it must be kept even once finished and
    /// delivered. The frontend clears this when it stops showing it.
    pub pinned: bool,
    /// This agent's durable transcript writer (append-only jsonl), when it has
    /// one. Every event recorded against this agent — its delegated run OR a
    /// steered turn — is appended here, so the on-disk transcript is complete
    /// regardless of which path drove the turn.
    pub transcript: Option<std::sync::Arc<std::sync::Mutex<crate::transcript_log::TranscriptLog>>>,
    /// The directory this run's transcript is written to, when it has one —
    /// half of the run's durable identity ([`AgentEntry::transcript_stem`] is the
    /// other), carrying both the machine directory and the session-relative form
    /// a [`crate::PersistedSubagentRun`] stores. `None` for the session's own
    /// agent and for a run that never got a transcript.
    ///
    /// Here so [`AgentRegistry::register_restored_run`] can tell "a run this
    /// process still has live" from "a pointer from the saved session" without
    /// asking the transcript file, which may not have opened.
    pub transcript_dir: Option<crate::ChildTranscriptDir>,
    /// The file stem of this run's transcript in
    /// [`AgentEntry::transcript_dir`] (`NNN-<slug>`): its durable
    /// [`crate::SubagentId`], minted at spawn even when there is no transcript
    /// directory. `None` only for the session's own agent.
    pub transcript_stem: Option<crate::SubagentId>,
    /// The saved session this row was **restored** from, when it did not come from
    /// a run spawned in this process. `None` for every live agent.
    ///
    /// A restored run has no live events — its own `Agent`, its mailbox and its
    /// event log all died with the process that ran it — so its pane's
    /// transcript comes from [`RestoredRun::history`] instead of a replay. Slice 2
    /// is what gives it an `Agent` again: it rebuilds one from
    /// [`RestoredRun::record`]'s scope (`read_only`, `allowed_tools`, `sandbox`,
    /// model, endpoint) and **never** from a default. Until then it is view-only.
    pub restored: Option<Arc<RestoredRun>>,
    /// When a delegated run settled, and the wait its task holds while it stays
    /// addressable for one more prompt. See [`Retention`].
    ///
    /// Kept on the entry rather than in a side map because it is a property of
    /// *this* run: `AgentEntry::disposable` decides retention from it, and
    /// `task_cancel` stamps it for a run it aborted mid-flight.
    pub retention: Retention,
    /// Whether this background sub-agent is currently granted same-session peer
    /// DM access to its live siblings. Always `false` by default and dropped
    /// automatically when the task ends, is cancelled, or is released.
    pub peer_access: bool,
}

impl AgentEntry {
    /// This is the agent the session belongs to. **The one asymmetry**, stated
    /// here so nobody restates it: it is never pruned and never unpinned, because
    /// it is the conversation rather than a task within it. Everything else about
    /// an agent is its configuration.
    pub fn owns_session(&self) -> bool {
        self.key == MAIN_KEY
    }

    /// The stable transcript identity of this agent: [`crate::AgentRef::Main`] for the
    /// session's own agent, and [`crate::AgentRef::Sub`] carrying its durable
    /// transcript stem for every sub-agent run. `None` for a row that is
    /// neither — a non-main entry with no stem has no durable identity.
    pub fn agent_ref(&self) -> Option<crate::AgentRef> {
        if self.owns_session() {
            Some(crate::AgentRef::Main)
        } else {
            self.transcript_stem.clone().map(crate::AgentRef::Sub)
        }
    }

    /// Whether this entry is a **view-only** restored run — history from a
    /// previous session with no live [`crate::Agent`] behind it. A restored run
    /// that rebuilt into a live steerable agent still keeps its [`Self::restored`]
    /// history for initial pane seeding, so `agent.is_none()` is what
    /// distinguishes view-only history from a live rebuilt run.
    pub fn is_view_only_restored(&self) -> bool {
        self.restored.is_some() && self.agent.is_none()
    }

    /// Whether this entry may be dropped: its work is done, its caller has its
    /// result, nobody is looking at it, and — for a delegated run — its retention
    /// window has passed.
    pub(super) fn disposable(&self, window: std::time::Duration) -> bool {
        // A view-only restored row is not work — it is the session's own durable
        // history of a run that finished before this process started, and pruning
        // it would delete the only view of a transcript that still exists on disk
        // (nothing re-registers it until the next adopt).
        !self.owns_session()
            && !self.is_view_only_restored()
            && !self.running
            && self.done
            && self.delivered
            && !self.pinned
            && self.retention_passed(window)
    }

    /// Whether a finished delegated run's retention window is over. Everything
    /// that is not a delegated run (`bg_id` is the model-facing `task#N`) passes
    /// at once: only a `task` sub-agent is retained past its delivery, so one more
    /// prompt can reach the agent that has the context.
    ///
    /// A run whose own task is still waiting ([`Retention::linger`]) is never over:
    /// the task is what would run a further prompt, and the wait ends only by
    /// accepting one or by the same window closing — see
    /// [`AgentRegistry::await_steer`]. Pruning it here would drop the agent out
    /// from under a `send_prompt` that already reported `Delivered`.
    fn retention_passed(&self, window: std::time::Duration) -> bool {
        self.bg_id.is_none()
            || (self.retention.linger.is_none()
                && crate::turn_state::retention_expired(
                    self.retention.finished_at,
                    std::time::SystemTime::now(),
                    window,
                ))
    }
}
