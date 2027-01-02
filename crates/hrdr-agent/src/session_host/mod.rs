//! The session seam: one [`SessionService`] starts [`SessionHandle`]s, and each
//! host owns an agent's startup, turns, input queue, ask queue and event log.

mod ask;
mod attach;
mod detach;
mod events;
mod fork;
mod host;
mod ipc;
mod list;
mod owner;
mod persist;
// TEMPORARY: never lands on main.
#[cfg(test)]
pub(crate) mod probe;
mod resume;
mod service;
mod startup;
mod stream;
mod turns;
mod types;
mod wait;
mod writers;

#[cfg(test)]
mod owner_tests;
#[cfg(test)]
mod persist_tests;
#[cfg(test)]
mod tests;

pub use attach::attach_main_agent;
pub use detach::{
    DetachError,
    DetachSpec,
    DetachedOwner,
    spawn_detached,
};
pub use events::{
    missed_events_notice,
    missed_events_record,
};
pub use host::SessionHandle;
pub use hrdr_transcript::{
    AgentRef,
    SubagentId,
};
pub use ipc::{
    OwnerClient,
    fetch_snapshot,
};
pub use owner::{
    OwnerDescriptor,
    OwnerRequest,
    find_live_owner,
    find_owner_started_by,
    list_live_owners,
    read_owner_record,
    read_owner_request,
    reap_owner_descriptor,
    resolve_linger,
    run_owner,
    take_owner_failure,
    write_owner_failure,
};
pub use service::SessionService;
pub use types::{
    AskId,
    AskKind,
    AskPolicy,
    AskReply,
    CommandAck,
    EventCursor,
    FailureKind,
    Narrowing,
    PendingAsk,
    Persistence,
    PromptContext,
    ResumeOptions,
    SessionCommand,
    SessionError,
    SessionEvent,
    SessionEventBody,
    SessionId,
    SessionPolicy,
    SessionReport,
    SessionServiceConfig,
    SessionSnapshot,
    SessionSpec,
    SessionStatus,
    SessionSummary,
    SubmitOutcome,
    TrustMode,
    TurnOutcome,
    WaitOutcome,
};

use std::time::Duration;

/// A client of one session, in-process ([`SessionHandle`]) or over a wire
/// (a detached owner IPC, the hub node client).
#[async_trait::async_trait]
pub trait SessionClient: Send + Sync {
    /// Apply a command to the session.
    ///
    /// # Errors
    ///
    /// Returns the error the host reports for the command.
    async fn command(&self, command: SessionCommand) -> Result<CommandAck, SessionError>;

    /// The session's current snapshot.
    fn snapshot(&self) -> SessionSnapshot;

    /// Wait for events after `from`, returning a bounded page.
    ///
    /// # Errors
    ///
    /// Returns a [`SessionError`] if the wait cannot be served.
    async fn wait(&self, from: EventCursor, timeout: Duration)
    -> Result<WaitOutcome, SessionError>;

    /// Close the session, returning the `SessionEnd` hook notes.
    ///
    /// # Errors
    ///
    /// Returns a [`SessionError`] if closing fails.
    async fn close(&self) -> Result<Vec<String>, SessionError>;
}

#[async_trait::async_trait]
impl SessionClient for SessionHandle {
    async fn command(&self, command: SessionCommand) -> Result<CommandAck, SessionError> {
        SessionHandle::command(self, command).await
    }

    fn snapshot(&self) -> SessionSnapshot {
        SessionHandle::snapshot(self)
    }

    async fn wait(
        &self,
        from: EventCursor,
        timeout: Duration,
    ) -> Result<WaitOutcome, SessionError> {
        SessionHandle::wait(self, from, timeout).await
    }

    async fn close(&self) -> Result<Vec<String>, SessionError> {
        SessionHandle::close(self).await
    }
}
