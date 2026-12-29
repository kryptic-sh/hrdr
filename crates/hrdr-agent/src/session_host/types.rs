//! The session seam's public vocabulary: identity, specs, commands, events,
//! snapshots and errors.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::AgentRef;
use crate::{AgentConfig, AgentEvent, ModelRef, Steer, TurnEndReason};

/// The durable identity of one session.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(String);

impl SessionId {
    /// Wrap a session id string.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// The id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for SessionId {
    fn from(id: String) -> Self {
        Self(id)
    }
}

impl AsRef<str> for SessionId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// A position in a host's append-only event log. Cursor zero means "from the
/// beginning"; the first event is at one.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct EventCursor(u64);

impl EventCursor {
    /// A cursor at `position`; zero reads from the beginning.
    pub const fn new(position: u64) -> Self {
        Self(position)
    }

    /// The raw cursor position.
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl From<u64> for EventCursor {
    fn from(position: u64) -> Self {
        Self(position)
    }
}

impl From<EventCursor> for u64 {
    fn from(cursor: EventCursor) -> Self {
        cursor.0
    }
}

/// Whether a session writes its state to disk or keeps it in memory for its
/// lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Persistence {
    /// Persist the session.
    Save,
    /// Keep everything in memory; nothing is written to session files.
    Ephemeral,
}

/// The trust decision a frontend made for a session's working directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustMode {
    /// The working directory is trusted; project instructions and hooks apply.
    Trusted,
    /// The working directory is untrusted; it runs jailed and reads no project
    /// instructions.
    Untrusted,
}

/// How the host answers a tool's blocking question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskPolicy {
    /// There is no interactive client, so every ask fails closed immediately.
    FailClosed,
}

/// Read-only inputs a frontend needs to prepare an outgoing prompt for the
/// session's main agent.
#[derive(Clone)]
pub struct PromptContext {
    /// The agent's resolved confinement policy.
    pub sandbox_policy: Arc<hrdr_tools::SandboxPolicy>,
    /// Names of the sub-agents the agent can delegate to.
    pub agent_names: Vec<String>,
    /// The agent's working directory.
    pub cwd: PathBuf,
    /// Whether project-scoped instructions may be read from the working tree.
    pub project_instructions: crate::ProjectInstructions,
    /// The agent's current TODO list.
    pub todos: Vec<hrdr_tools::TodoItem>,
    /// Whether tool-result path labels use Unix-style separators.
    pub unix_style_paths: bool,
}

/// What a frontend asks the service to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSpec {
    /// The working directory the session's tools operate in.
    pub cwd: PathBuf,
    /// The model to run on; `None` uses the service config's model.
    pub model: Option<ModelRef>,
    /// An explicit display name; `None` derives one from the working directory.
    pub name: Option<String>,
    /// The agent profile to run as; `None` uses the service config's setup.
    pub profile: Option<String>,
    /// Whether the session saves its state.
    pub persistence: Persistence,
}

/// One session as the listing reports it: a live host or a saved session on
/// disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    /// The session's durable identity.
    pub id: SessionId,
    /// The session's working directory.
    pub cwd: PathBuf,
    /// The session's display name, when it has one.
    pub name: Option<String>,
    /// Whether this process holds a live host for the session.
    pub live: bool,
    /// The live session's status; `None` for a session that is only on disk.
    pub status: Option<SessionStatus>,
    /// Unix milliseconds of the session's last change.
    pub updated_at_ms: i64,
    /// The model the session ran on, when it could be read.
    pub model: Option<ModelRef>,
}

/// A command sent to a session host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionCommand {
    /// Submit a message for an agent, starting a turn when it is idle.
    Submit {
        /// The agent the message is for.
        to: AgentRef,
        /// The message to deliver.
        steer: Steer,
    },
    /// Cancel an agent's in-flight turn.
    Cancel {
        /// The agent whose turn is cancelled.
        to: AgentRef,
        /// Return queued user input to the caller instead of discarding it.
        restore_queued: bool,
    },
}

/// The host's answer to a [`SessionCommand`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandAck {
    /// The command was accepted.
    Accepted {
        /// What submitting the message did.
        submit: SubmitOutcome,
    },
    /// The cancel command ran.
    Cancelled {
        /// Queued input returned to the caller, in submission order.
        restored: Vec<Steer>,
    },
    /// The command was refused.
    Refused(SessionError),
}

/// What a submit did with its message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitOutcome {
    /// The agent was idle; the host reserved and started a turn.
    Started,
    /// The agent was busy; the message joined its input queue.
    Queued,
}

/// One event in a host's append-only log.
#[derive(Debug, Clone)]
pub struct SessionEvent {
    /// The host log position of this event.
    pub cursor: EventCursor,
    /// What happened.
    pub body: SessionEventBody,
}

/// The body of one [`SessionEvent`].
#[derive(Debug, Clone)]
pub enum SessionEventBody {
    /// A stamped canonical transcript event.
    Record {
        /// The agent whose transcript recorded the event.
        agent: AgentRef,
        /// The stamped canonical event.
        record: hrdr_transcript::Event,
    },
    /// A live-only event that adds no transcript row.
    Live {
        /// The agent that emitted the event.
        agent: AgentRef,
        /// The live event.
        event: AgentEvent,
    },
    /// A turn on `agent` ended.
    TurnEnded {
        /// The agent whose turn ended.
        agent: AgentRef,
        /// How the turn ended.
        outcome: TurnOutcome,
    },
    /// The session host closed; no events follow it.
    Closed,
}

/// How one turn ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnOutcome {
    /// The turn finished normally.
    Ended(TurnEndReason),
    /// The turn was cancelled.
    Cancelled,
    /// The turn failed.
    Failed {
        /// The failure's class.
        kind: FailureKind,
        /// The failure message for the user.
        message: String,
    },
}

/// The class of a failed turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// The session reached its cost cap.
    MaxCost,
    /// The run could not be configured or enforced.
    Config,
    /// The provider or model call failed.
    Provider,
    /// A lifecycle hook blocked the turn.
    Hook,
}

/// A point-in-time view of a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSnapshot {
    /// The session's durable identity.
    pub id: SessionId,
    /// The session's working directory.
    pub cwd: PathBuf,
    /// The model the session runs on.
    pub model: ModelRef,
    /// What the session is doing now.
    pub status: SessionStatus,
    /// How many messages are queued for the session's main agent.
    pub queued: usize,
    /// The outcome of the last finished turn, if any.
    pub last_turn: Option<TurnOutcome>,
    /// The newest cursor in the host's event log.
    pub event_head: EventCursor,
    /// Unix milliseconds when the session last changed state.
    pub updated_at_ms: i64,
}

/// What a session is doing now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionStatus {
    /// Nothing is running or queued.
    Idle,
    /// A turn is running.
    Running {
        /// The host's id for the running turn.
        turn: u64,
    },
    /// No turn is running, but `on` will still report.
    Waiting {
        /// What the session is waiting on.
        on: Vec<String>,
    },
    /// The agent's context is being compacted.
    Compacting,
    /// A cancel is settling.
    Cancelling,
}

/// The result of waiting for events on a session.
#[derive(Debug, Clone)]
pub struct WaitOutcome {
    /// The bounded page of events after the requested cursor.
    pub events: Vec<SessionEvent>,
    /// The cursor after the last returned event, or the requested cursor when
    /// nothing was returned.
    pub next: EventCursor,
    /// The session's snapshot after the page was read.
    pub snapshot: SessionSnapshot,
    /// The first `TurnEnded` outcome in the returned page, if one landed there.
    pub turn_ended: Option<TurnOutcome>,
    /// Whether the wait timed out without new events.
    pub timed_out: bool,
    /// Whether more events follow past `next`.
    pub has_more: bool,
}

/// Why a session operation failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    /// No such session, agent or cursor target exists.
    Unknown,
    /// The working directory was not trusted for this operation.
    Untrusted,
    /// The operation was refused for a stated reason.
    Refused(String),
    /// The agent's input queue is full.
    QueueFull,
    /// The message alone exceeds the queue budget.
    TooLarge {
        /// How many bytes the message costs.
        bytes: usize,
    },
    /// The session could not be configured.
    Config(String),
    /// A provider or model operation failed.
    Provider(String),
    /// A filesystem or process I/O operation failed.
    Io(String),
    /// Another live instance holds the session's open lock.
    Busy {
        /// Who holds the lock, when known (PID and start time).
        holder: Option<String>,
    },
    /// The session handle was closed.
    Closed,
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown => f.write_str("unknown session"),
            Self::Untrusted => f.write_str("untrusted working directory"),
            Self::Refused(reason) => write!(f, "refused: {reason}"),
            Self::QueueFull => f.write_str("session queue is full"),
            Self::TooLarge { bytes } => write!(f, "message too large: {bytes} bytes"),
            Self::Config(message) => write!(f, "config: {message}"),
            Self::Provider(message) => write!(f, "provider: {message}"),
            Self::Io(message) => write!(f, "io: {message}"),
            Self::Busy {
                holder: Some(holder),
            } => write!(f, "session is busy ({holder})"),
            Self::Busy { holder: None } => f.write_str("session is busy"),
            Self::Closed => f.write_str("session is closed"),
        }
    }
}

impl std::error::Error for SessionError {}

/// The base configuration and policy every session the service starts inherits.
#[derive(Debug, Clone)]
pub struct SessionServiceConfig {
    /// The base agent configuration.
    pub config: AgentConfig,
    /// The trust decision applied to every session.
    pub trust: TrustMode,
    /// How asks are answered.
    pub ask_policy: AskPolicy,
}
