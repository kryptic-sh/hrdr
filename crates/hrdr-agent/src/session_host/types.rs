//! The session seam's public vocabulary: identity, specs, commands, events,
//! snapshots and errors.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{
    Deserialize,
    Serialize,
};

use super::AgentRef;
use crate::{
    AgentConfig,
    AgentEvent,
    AgentUsage,
    ModelRef,
    Steer,
    TurnEndReason,
};

pub use hrdr_tools::Narrowing;
pub use hrdr_tools::{
    AskKind,
    AskReply,
};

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Persistence {
    /// Persist the session.
    Save,
    /// Keep everything in memory; nothing is written to session files.
    Ephemeral,
}

/// The trust decision a frontend made for a session's working directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
    /// Interactive clients answer asks; the first valid answer wins.
    Interactive,
}

/// The host's identifier for one pending interactive ask.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct AskId(u64);

impl AskId {
    /// An ask id for `id`.
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    /// The raw ask id.
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for AskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<u64> for AskId {
    fn from(id: u64) -> Self {
        Self(id)
    }
}

/// One pending interactive ask as the seam reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingAsk {
    /// The host's id for this ask, which `SessionCommand::Answer` names.
    pub id: AskId,
    /// The agent whose tool is waiting for the answer.
    pub agent: AgentRef,
    /// What kind of question this is.
    pub kind: AskKind,
    /// The question shown to the user.
    pub question: String,
    /// The options offered, in order.
    pub options: Vec<String>,
}

impl PendingAsk {
    /// This ask as the session file saves it, or `None` when no resume could
    /// restore it.
    ///
    /// Only a queued question to the main agent outlives the process: its tool
    /// call returned when it was asked, so its answer still reaches the agent
    /// as a message. A blocking ask (a guardrail approval, a provider
    /// permission) belongs to the tool call that asked it, and a delegated
    /// agent is never asked a question.
    pub fn persisted(&self) -> Option<crate::PersistedAsk> {
        (self.agent == AgentRef::Main && !self.kind.is_blocking()).then(|| crate::PersistedAsk {
            id: self.id.get(),
            question: self.question.clone(),
            options: self.options.clone(),
        })
    }
}

impl From<&crate::PersistedAsk> for PendingAsk {
    /// The ask a saved question restores: a queued question to the main agent,
    /// at the id the model was told.
    fn from(persisted: &crate::PersistedAsk) -> Self {
        Self {
            id: AskId::new(persisted.id),
            agent: AgentRef::Main,
            kind: AskKind::Question,
            question: persisted.question.clone(),
            options: persisted.options.clone(),
        }
    }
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
    /// The agent's registered tool names, for the built-in skill gate on `:name`
    /// expansion ([`crate::retain_skills_for_tools`]).
    pub tool_names: Vec<String>,
    /// Whether tool-result path labels use Unix-style separators.
    pub unix_style_paths: bool,
}

/// What a frontend asks the service to start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// Frontend capability narrowing for this session; it can only remove
    /// capability, never add any.
    pub narrowing: Narrowing,
    /// Whether the host waits for delegated sub-agents and background work
    /// after a turn ends and starts delivery turns for owed reports.
    #[serde(default)]
    pub wait_for_subagents: bool,
}

/// Optional narrow-only changes applied when resuming a saved session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeOptions {
    /// A model to run the resumed session on; `None` keeps the saved model
    /// (falling back to the service config when it no longer resolves).
    pub model: Option<ModelRef>,
    /// A narrow-only agent profile to re-apply on top of the persisted state.
    pub profile: Option<String>,
    /// Frontend capability narrowing; adds to persisted narrowing and never
    /// lifts a saved `read_only`.
    pub narrowing: Narrowing,
    /// The frontend's trust decision for this session's working directory;
    /// `None` uses the service config's trust decision.
    pub trust: Option<TrustMode>,
    /// Whether the resumed host waits for delegated sub-agents and background
    /// work after a turn ends and starts delivery turns for owed reports, as
    /// [`SessionSpec::wait_for_subagents`](crate::SessionSpec) asks of a
    /// started session. A frontend that awaits delegated reports has to say so
    /// here: the saved session does not record it.
    pub wait_for_subagents: bool,
}

/// The policy a live session runs under: its effective sandbox mode, the
/// read-only posture and the zero-capability flags a frontend narrowed, plus
/// the profile it runs as when one was selected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPolicy {
    /// The effective filesystem confinement mode.
    pub sandbox: hrdr_tools::SandboxMode,
    /// Whether the session runs read-only (its tools cannot write).
    pub read_only: bool,
    /// Whether detached background commands are refused.
    pub no_background: bool,
    /// Whether repeating background watches are refused.
    pub no_watches: bool,
    /// Whether cross-session messaging is disabled.
    pub no_messaging: bool,
    /// The agent profile the session runs as, when one was chosen.
    pub profile: Option<String>,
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
        /// Return queued user input to the caller instead of discarding it; an
        /// attached host leaves the mailbox intact for its caller's relaunch.
        restore_queued: bool,
    },
    /// Answer a pending interactive ask.
    Answer {
        /// The ask being answered.
        id: AskId,
        /// The user's answer.
        reply: AskReply,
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
        /// Queued user input returned to the caller, in submission order.
        restored: Vec<Steer>,
    },
    /// An interactive ask was answered.
    Answered,
    /// The command was refused.
    Refused(SessionError),
}

/// What a submit did with its message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
    /// A turn on `agent` started and was released to run.
    TurnStarted {
        /// The agent whose turn started.
        agent: AgentRef,
        /// The registry turn generation this turn belongs to.
        generation: u64,
    },
    /// A turn on `agent` ended.
    TurnEnded {
        /// The agent whose turn ended.
        agent: AgentRef,
        /// How the turn ended.
        outcome: TurnOutcome,
        /// The registry turn generation this outcome belongs to.
        generation: u64,
    },
    /// An interactive ask is waiting for an answer.
    Ask {
        /// The pending ask.
        ask: PendingAsk,
    },
    /// A pending ask closed without accepting another answer.
    AskClosed {
        /// The ask that closed.
        id: AskId,
    },
    /// The session host closed; no events follow it.
    Closed,
}

/// How one turn ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
        /// Whether the turn failed by panicking rather than a clean error.
        #[serde(default)]
        panicked: bool,
    },
}

/// The class of a failed turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    /// The main agent's token and cost counters.
    pub usage: AgentUsage,
    /// Estimated session spend in USD (including sub-agents).
    pub cost_usd: f64,
    /// Whether [`cost_usd`](Self::cost_usd) is only a floor.
    pub cost_partial: bool,
    /// The configured per-session cost cap, if any.
    pub max_cost_usd: Option<f64>,
    /// The policy the session runs under.
    pub policy: SessionPolicy,
    /// Whether the session's working directory was trusted by its frontend.
    pub trusted: bool,
    /// The interactive asks waiting for an answer, in arrival order.
    #[serde(default)]
    pub pending_asks: Vec<PendingAsk>,
}

/// The outcome of a completed session turn as a report reports it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionReport {
    /// The main agent's final assistant text after `from_cursor`.
    pub final_text: String,
    /// The cursor the report starts from (zero when the caller did not name one).
    pub from_cursor: EventCursor,
    /// The last main-agent `turn_ended` event after `from_cursor`, if any.
    pub turn_end: Option<TurnOutcome>,
    /// The main agent's token and cost counters.
    pub usage: AgentUsage,
    /// Estimated session spend in USD (including sub-agents).
    pub cost_usd: f64,
    /// Whether [`cost_usd`](Self::cost_usd) is only a floor.
    pub cost_partial: bool,
    /// A failed tool, guardrail or turn error after `from_cursor`, if any.
    pub error: Option<String>,
    /// How many events after `from_cursor` the host log no longer holds. The
    /// fields above are kept apart from the log and still cover them.
    #[serde(default)]
    pub missed_events: u64,
}

/// What a session is doing now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// The first main-agent `TurnEnded` outcome in the returned page, if one
    /// landed there; a sub-agent's turn ending never terminates the page.
    pub turn_ended: Option<TurnOutcome>,
    /// Whether the wait timed out without new events.
    pub timed_out: bool,
    /// Whether more events follow past `next`.
    pub has_more: bool,
    /// How many events between the requested cursor and `next` the bounded
    /// host log had already dropped. Zero for a reader that keeps up.
    pub missed_events: u64,
}

/// Why a session operation failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// The session owner's local IPC endpoint is dead or refused the connection.
    Unreachable(String),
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
            Self::Unreachable(message) => f.write_str(message),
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
