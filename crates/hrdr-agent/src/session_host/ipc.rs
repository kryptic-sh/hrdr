//! Framed JSON request/response protocol between `hrdr mcp` (or another
//! frontend) and one detached session owner over a same-user local endpoint.
//!
//! The endpoint transport and its same-user credential check come from
//! [`hrdr_tools::local_ipc`] (Unix socket or Windows named pipe); every request
//! additionally carries the owner's 32-byte hex bearer token, checked in
//! constant time before deserializing into a command or acting on it. Frames
//! are bounded by [`MAX_MCP_MESSAGE_BYTES`].

use std::io;
use std::path::{
    Path,
    PathBuf,
};
use std::sync::{
    Arc,
    Mutex,
    PoisonError,
};
use std::time::Duration;

use hrdr_tools::local_ipc::{
    Connection,
    EndpointId,
    Listener,
    UserDirectory,
};
use hrdr_tools::mcp::protocol::{
    MAX_MCP_MESSAGE_BYTES,
    constant_time_eq,
};
use serde::{
    Deserialize,
    Serialize,
};

use super::AgentRef;
use super::owner::OwnerDescriptor;
use super::types::{
    AskId,
    AskReply,
    CommandAck,
    EventCursor,
    PendingAsk,
    SessionCommand,
    SessionError,
    SessionEvent,
    SessionEventBody,
    SessionReport,
    SessionSnapshot,
    SessionStatus,
    SubmitOutcome,
    TurnOutcome,
    WaitOutcome,
};
use crate::Steer;

const CONNECT_DEADLINE: Duration = Duration::from_secs(5);
const REQUEST_DEADLINE: Duration = Duration::from_secs(30);
const WAIT_MARGIN: Duration = Duration::from_secs(10);
const ATTACH_DEADLINE: Duration = Duration::from_secs(60 * 60 * 24 * 365);

/// Open the private per-user directory holding this session IPC scope.
///
/// `HRDR_IPC_DIR` (set by the test sandbox) replaces the system location so
/// tests never touch the real runtime directory.
pub(super) fn session_user_directory() -> io::Result<UserDirectory> {
    UserDirectory::open_in(&session_parent()?)
}

/// The per-user session IPC parent directory, created with owner-only
/// permissions and validated before use.
pub(super) fn session_parent() -> io::Result<PathBuf> {
    let path = if let Some(dir) = std::env::var_os("HRDR_IPC_DIR").filter(|dir| !dir.is_empty()) {
        PathBuf::from(dir).join("sessions")
    } else {
        default_parent()?
    };
    ensure_private_dir(&path)
}

#[cfg(target_os = "linux")]
fn default_parent() -> io::Result<PathBuf> {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty()) {
        return Ok(PathBuf::from(runtime).join("hrdr").join("sessions"));
    }
    // SAFETY: geteuid has no pointer arguments or preconditions.
    let uid = unsafe { libc::geteuid() };
    Ok(std::env::temp_dir()
        .join(format!("hrdr-{uid}"))
        .join("sessions"))
}

#[cfg(any(target_os = "macos", all(test, unix)))]
fn macos_session_parent_for_uid(uid: u32) -> PathBuf {
    // `sun_path` is 104 bytes including the NUL terminator; `/tmp` resolves to
    // `/private/tmp` on macOS, so the uid and a short suffix still leave room
    // for `hrdr-ipc-<uid>/<pid>-<32hex>`.
    PathBuf::from(format!("/tmp/hrdr-{uid}-s"))
}

#[cfg(target_os = "macos")]
fn default_parent() -> io::Result<PathBuf> {
    // SAFETY: geteuid has no pointer arguments or preconditions.
    let uid = unsafe { libc::geteuid() };
    Ok(macos_session_parent_for_uid(uid))
}

#[cfg(windows)]
fn default_parent() -> io::Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .filter(|base| !base.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("LOCALAPPDATA is not set"))?;
    Ok(base.join("hrdr").join("run"))
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn default_parent() -> io::Result<PathBuf> {
    // SAFETY: geteuid has no pointer arguments or preconditions.
    let uid = unsafe { libc::geteuid() };
    Ok(std::env::temp_dir()
        .join(format!("hrdr-{uid}"))
        .join("sessions"))
}

#[cfg(not(any(unix, windows)))]
fn default_parent() -> io::Result<PathBuf> {
    Ok(std::env::temp_dir().join("hrdr").join("sessions"))
}

/// Create `path` and enforce owner-only mode on Unix.
pub(super) fn ensure_private_dir(path: &Path) -> io::Result<PathBuf> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{
            MetadataExt,
            PermissionsExt,
        };
        let metadata = std::fs::symlink_metadata(path)?;
        // SAFETY: geteuid has no pointer arguments or preconditions.
        let uid = unsafe { libc::geteuid() };
        if !metadata.is_dir() || metadata.uid() != uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "insecure session IPC directory",
            ));
        }
        if metadata.mode() & 0o7777 != 0o700 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(path.to_path_buf())
}

/// Directory holding owner metadata records and failure notes.
pub(super) fn owner_directory() -> io::Result<PathBuf> {
    ensure_private_dir(&session_parent()?.join("owners"))
}

/// One request sent to a session owner.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(super) enum IpcRequest {
    Attach {
        token: String,
    },
    Ping {
        token: String,
    },
    Snapshot {
        token: String,
    },
    Command {
        token: String,
        command: WireCommand,
    },
    Wait {
        token: String,
        from: EventCursor,
        timeout_ms: u64,
    },
    Report {
        token: String,
        #[serde(default)]
        from: Option<EventCursor>,
    },
    Close {
        token: String,
    },
}

/// One response from a session owner.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum IpcResponse {
    Attached { snapshot: SessionSnapshot },
    Pong { snapshot: SessionSnapshot },
    Snapshot { snapshot: SessionSnapshot },
    Ack { ack: WireCommandAck },
    Page { page: WireWaitOutcome },
    Report { report: SessionReport },
    Closed { notes: Vec<String> },
    Error { error: SessionError },
}

/// The result of checking a raw frame's token and parsing its request.
pub(super) enum ParsedRequest {
    Request(IpcRequest),
    Unauthorized,
    Malformed,
}

/// Check `expected_token` in constant time and parse the framed request.
pub(super) fn parse_request(bytes: &[u8], expected_token: &str) -> ParsedRequest {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return ParsedRequest::Malformed;
    };
    let provided = value.get("token").and_then(serde_json::Value::as_str);
    if !provided.is_some_and(|provided| {
        !provided.is_empty()
            && !expected_token.is_empty()
            && constant_time_eq(provided.as_bytes(), expected_token.as_bytes())
    }) {
        return ParsedRequest::Unauthorized;
    }
    match serde_json::from_value(value) {
        Ok(request) => ParsedRequest::Request(request),
        Err(_) => ParsedRequest::Malformed,
    }
}

pub(super) async fn write_response(
    connection: &mut Connection,
    response: &IpcResponse,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(response).map_err(io::Error::other)?;
    if bytes.len() > MAX_MCP_MESSAGE_BYTES {
        let too_large = IpcResponse::Error {
            error: SessionError::TooLarge { bytes: bytes.len() },
        };
        let small = serde_json::to_vec(&too_large).map_err(io::Error::other)?;
        return connection
            .write_frame_bounded(&small, REQUEST_DEADLINE, MAX_MCP_MESSAGE_BYTES)
            .await;
    }
    connection
        .write_frame_bounded(&bytes, REQUEST_DEADLINE, MAX_MCP_MESSAGE_BYTES)
        .await
}

/// Whether an endpoint transport error means the owner is definitely gone,
/// rather than a transient failure that may leave a healthy owner running.
pub(super) fn is_dead_endpoint(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::NotConnected
    )
}

fn transport_error(context: &str, error: io::Error) -> SessionError {
    let message = format!("{context}: {error}");
    if is_dead_endpoint(&error) {
        SessionError::Unreachable(message)
    } else {
        SessionError::Io(message)
    }
}

pub(super) async fn read_response(
    connection: &mut Connection,
    deadline: Duration,
) -> Result<IpcResponse, SessionError> {
    let bytes = connection
        .read_frame_bounded(deadline, MAX_MCP_MESSAGE_BYTES)
        .await
        .map_err(|error| transport_error("session owner IPC read failed", error))?;
    serde_json::from_slice(&bytes)
        .map_err(|error| SessionError::Io(format!("invalid session owner IPC response: {error}")))
}

async fn exchange(
    descriptor: &OwnerDescriptor,
    request: &IpcRequest,
    deadline: Duration,
) -> Result<IpcResponse, SessionError> {
    let directory = session_user_directory()
        .map_err(|error| SessionError::Io(format!("session IPC directory: {error}")))?;
    let mut connection = Connection::connect(&directory, &descriptor.endpoint, CONNECT_DEADLINE)
        .await
        .map_err(|error| transport_error("session owner is not reachable", error))?;
    let bytes = serde_json::to_vec(request)
        .map_err(|error| SessionError::Io(format!("encode session IPC request: {error}")))?;
    connection
        .write_frame_bounded(&bytes, deadline, MAX_MCP_MESSAGE_BYTES)
        .await
        .map_err(|error| transport_error("session IPC write failed", error))?;
    read_response(&mut connection, deadline).await
}

/// Ask a live owner for its current snapshot without attaching.
///
/// # Errors
///
/// Returns the transport or owner error when the owner cannot be reached.
pub async fn fetch_snapshot(descriptor: &OwnerDescriptor) -> Result<SessionSnapshot, SessionError> {
    match exchange(
        descriptor,
        &IpcRequest::Snapshot {
            token: descriptor.token.clone(),
        },
        REQUEST_DEADLINE,
    )
    .await?
    {
        IpcResponse::Snapshot { snapshot } | IpcResponse::Pong { snapshot } => Ok(snapshot),
        IpcResponse::Error { error } => Err(error),
        _ => Err(SessionError::Io(
            "session owner answered an unexpected frame".to_string(),
        )),
    }
}

/// A client connected to one live detached session owner.
///
/// The client keeps a persistent attachment connection open for its lifetime;
/// dropping the last clone disconnects it and starts the owner's linger window.
#[derive(Clone)]
pub struct OwnerClient {
    inner: Arc<OwnerClientInner>,
}

struct OwnerClientInner {
    descriptor: OwnerDescriptor,
    _attach: tokio::sync::Mutex<Option<Connection>>,
    snapshot: Mutex<SessionSnapshot>,
}

impl OwnerClient {
    /// Connect to a live owner, authenticate with its token, and record the
    /// persistent attachment.
    ///
    /// # Errors
    ///
    /// Returns a [`SessionError`] when the owner cannot be reached or refuses
    /// the token.
    pub async fn attach(descriptor: OwnerDescriptor) -> Result<Self, SessionError> {
        let directory = session_user_directory()
            .map_err(|error| SessionError::Io(format!("session IPC directory: {error}")))?;
        let mut connection =
            Connection::connect(&directory, &descriptor.endpoint, CONNECT_DEADLINE)
                .await
                .map_err(|error| transport_error("session owner is not reachable", error))?;
        let request = IpcRequest::Attach {
            token: descriptor.token.clone(),
        };
        let bytes = serde_json::to_vec(&request)
            .map_err(|error| SessionError::Io(format!("encode session IPC request: {error}")))?;
        connection
            .write_frame_bounded(&bytes, REQUEST_DEADLINE, MAX_MCP_MESSAGE_BYTES)
            .await
            .map_err(|error| transport_error("session IPC write failed", error))?;
        match read_response(&mut connection, REQUEST_DEADLINE).await? {
            IpcResponse::Attached { snapshot } => Ok(Self {
                inner: Arc::new(OwnerClientInner {
                    descriptor,
                    _attach: tokio::sync::Mutex::new(Some(connection)),
                    snapshot: Mutex::new(snapshot),
                }),
            }),
            IpcResponse::Error { error } => Err(error),
            _ => Err(SessionError::Io(
                "session owner refused an unexpected attach frame".to_string(),
            )),
        }
    }

    /// The owner's session descriptor.
    pub fn descriptor(&self) -> &OwnerDescriptor {
        &self.inner.descriptor
    }

    fn cached_snapshot(&self) -> SessionSnapshot {
        self.inner
            .snapshot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn update_snapshot(&self, snapshot: SessionSnapshot) {
        *self
            .inner
            .snapshot
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = snapshot;
    }

    async fn request(
        &self,
        request: IpcRequest,
        deadline: Duration,
    ) -> Result<IpcResponse, SessionError> {
        exchange(&self.inner.descriptor, &request, deadline).await
    }

    fn token(&self) -> String {
        self.inner.descriptor.token.clone()
    }

    /// Fetch a fresh snapshot from the owner.
    ///
    /// # Errors
    ///
    /// Returns the owner's error or a transport failure.
    pub async fn refresh_snapshot(&self) -> Result<SessionSnapshot, SessionError> {
        let response = self
            .request(
                IpcRequest::Snapshot {
                    token: self.token(),
                },
                REQUEST_DEADLINE,
            )
            .await?;
        match response {
            IpcResponse::Snapshot { snapshot } | IpcResponse::Pong { snapshot } => {
                self.update_snapshot(snapshot.clone());
                Ok(snapshot)
            }
            IpcResponse::Error { error } => Err(error),
            _ => Err(SessionError::Io(
                "session owner answered an unexpected snapshot frame".to_string(),
            )),
        }
    }

    /// Send one command to the owner.
    ///
    /// # Errors
    ///
    /// Returns the same error the local session seam would report.
    pub async fn command(&self, command: SessionCommand) -> Result<CommandAck, SessionError> {
        let wire = WireCommand::try_from(&command)?;
        let response = self
            .request(
                IpcRequest::Command {
                    token: self.token(),
                    command: wire,
                },
                REQUEST_DEADLINE,
            )
            .await?;
        match response {
            IpcResponse::Ack { ack } => Ok(CommandAck::from(ack)),
            IpcResponse::Error { error } => Err(error),
            _ => Err(SessionError::Io(
                "session owner answered an unexpected command frame".to_string(),
            )),
        }
    }

    /// Wait for an event page from the owner.
    ///
    /// # Errors
    ///
    /// Returns the owner's error or a transport failure.
    pub async fn wait(
        &self,
        from: EventCursor,
        timeout: Duration,
    ) -> Result<WaitOutcome, SessionError> {
        let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        let deadline = timeout + WAIT_MARGIN;
        let response = self
            .request(
                IpcRequest::Wait {
                    token: self.token(),
                    from,
                    timeout_ms,
                },
                deadline,
            )
            .await?;
        match response {
            IpcResponse::Page { page } => {
                self.update_snapshot(page.snapshot.clone());
                Ok(page.into())
            }
            IpcResponse::Error { error } => Err(error),
            _ => Err(SessionError::Io(
                "session owner answered an unexpected wait frame".to_string(),
            )),
        }
    }

    /// Ask the owner for a report since `from`.
    ///
    /// # Errors
    ///
    /// Returns the owner's error or a transport failure.
    pub async fn report(&self, from: Option<EventCursor>) -> Result<SessionReport, SessionError> {
        let response = self
            .request(
                IpcRequest::Report {
                    token: self.token(),
                    from,
                },
                REQUEST_DEADLINE,
            )
            .await?;
        match response {
            IpcResponse::Report { report } => Ok(report),
            IpcResponse::Error { error } => Err(error),
            _ => Err(SessionError::Io(
                "session owner answered an unexpected report frame".to_string(),
            )),
        }
    }

    /// Close the owner's session and stop it.
    ///
    /// # Errors
    ///
    /// Returns the owner's close error or a transport failure.
    pub async fn close(&self) -> Result<Vec<String>, SessionError> {
        let response = self
            .request(
                IpcRequest::Close {
                    token: self.token(),
                },
                REQUEST_DEADLINE,
            )
            .await?;
        match response {
            IpcResponse::Closed { notes } => {
                *self.inner._attach.lock().await = None;
                Ok(notes)
            }
            IpcResponse::Error { error } => Err(error),
            _ => Err(SessionError::Io(
                "session owner answered an unexpected close frame".to_string(),
            )),
        }
    }
}

#[async_trait::async_trait]
impl super::SessionClient for OwnerClient {
    async fn command(&self, command: SessionCommand) -> Result<CommandAck, SessionError> {
        OwnerClient::command(self, command).await
    }

    fn snapshot(&self) -> SessionSnapshot {
        self.cached_snapshot()
    }

    async fn wait(
        &self,
        from: EventCursor,
        timeout: Duration,
    ) -> Result<WaitOutcome, SessionError> {
        OwnerClient::wait(self, from, timeout).await
    }

    async fn close(&self) -> Result<Vec<String>, SessionError> {
        OwnerClient::close(self).await
    }
}

/// The owner-side handler loop for one persistent attachment connection.
///
/// Returns when the client disconnects.
pub(super) async fn hold_attachment(connection: &mut Connection) {
    let _ = connection
        .read_frame_bounded(ATTACH_DEADLINE, MAX_MCP_MESSAGE_BYTES)
        .await;
}

/// One queued steer handed back by a cancelled command over IPC.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct RestoredSteer {
    sent: String,
    display: String,
}

impl From<&Steer> for RestoredSteer {
    fn from(steer: &Steer) -> Self {
        Self {
            sent: steer.sent.clone(),
            display: steer.display.clone(),
        }
    }
}

impl From<RestoredSteer> for Steer {
    fn from(steer: RestoredSteer) -> Self {
        Self {
            sent: steer.sent,
            display: steer.display,
            attachments: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum WireCommand {
    Submit {
        to: AgentRef,
        sent: String,
        display: String,
    },
    Cancel {
        to: AgentRef,
        restore_queued: bool,
    },
    Answer {
        id: AskId,
        reply: AskReply,
    },
}

impl TryFrom<&SessionCommand> for WireCommand {
    type Error = SessionError;

    fn try_from(command: &SessionCommand) -> Result<Self, SessionError> {
        match command {
            SessionCommand::Submit { to, steer } => {
                if !steer.attachments.is_empty() {
                    return Err(SessionError::Refused(
                        "attachments are not supported over the session owner IPC".to_string(),
                    ));
                }
                Ok(Self::Submit {
                    to: to.clone(),
                    sent: steer.sent.clone(),
                    display: steer.display.clone(),
                })
            }
            SessionCommand::Cancel { to, restore_queued } => Ok(Self::Cancel {
                to: to.clone(),
                restore_queued: *restore_queued,
            }),
            SessionCommand::Answer { id, reply } => Ok(Self::Answer {
                id: *id,
                reply: reply.clone(),
            }),
        }
    }
}

impl From<WireCommand> for SessionCommand {
    fn from(command: WireCommand) -> Self {
        match command {
            WireCommand::Submit { to, sent, display } => Self::Submit {
                to,
                steer: Steer {
                    sent,
                    display,
                    attachments: Vec::new(),
                },
            },
            WireCommand::Cancel { to, restore_queued } => Self::Cancel { to, restore_queued },
            WireCommand::Answer { id, reply } => Self::Answer { id, reply },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum WireCommandAck {
    Accepted { submit: SubmitOutcome },
    Cancelled { restored: Vec<RestoredSteer> },
    Answered,
    Refused { error: SessionError },
}

impl From<&CommandAck> for WireCommandAck {
    fn from(ack: &CommandAck) -> Self {
        match ack {
            CommandAck::Accepted { submit } => Self::Accepted { submit: *submit },
            CommandAck::Cancelled { restored } => Self::Cancelled {
                restored: restored.iter().map(RestoredSteer::from).collect(),
            },
            CommandAck::Answered => Self::Answered,
            CommandAck::Refused(error) => Self::Refused {
                error: error.clone(),
            },
        }
    }
}

impl From<WireCommandAck> for CommandAck {
    fn from(ack: WireCommandAck) -> Self {
        match ack {
            WireCommandAck::Accepted { submit } => Self::Accepted { submit },
            WireCommandAck::Cancelled { restored } => Self::Cancelled {
                restored: restored.into_iter().map(Steer::from).collect(),
            },
            WireCommandAck::Answered => Self::Answered,
            WireCommandAck::Refused { error } => Self::Refused(error),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WireEventBody {
    Record {
        agent: AgentRef,
        record: hrdr_transcript::Event,
    },
    TurnStarted {
        agent: AgentRef,
        generation: u64,
    },
    TurnEnded {
        agent: AgentRef,
        outcome: TurnOutcome,
        generation: u64,
    },
    Ask {
        ask: PendingAsk,
    },
    AskClosed {
        id: AskId,
    },
    Closed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireEvent {
    cursor: EventCursor,
    body: WireEventBody,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct WireWaitOutcome {
    events: Vec<WireEvent>,
    next: EventCursor,
    snapshot: SessionSnapshot,
    turn_ended: Option<TurnOutcome>,
    timed_out: bool,
    has_more: bool,
    /// Absent from an owner started by an older version.
    #[serde(default)]
    missed_events: u64,
}

fn wire_event(event: SessionEvent) -> Option<WireEvent> {
    let body = match event.body {
        SessionEventBody::Record { agent, record } => WireEventBody::Record { agent, record },
        SessionEventBody::TurnStarted { agent, generation } => {
            WireEventBody::TurnStarted { agent, generation }
        }
        SessionEventBody::TurnEnded {
            agent,
            outcome,
            generation,
        } => WireEventBody::TurnEnded {
            agent,
            outcome,
            generation,
        },
        SessionEventBody::Ask { ask } => WireEventBody::Ask { ask },
        SessionEventBody::AskClosed { id } => WireEventBody::AskClosed { id },
        SessionEventBody::Closed => WireEventBody::Closed,
        SessionEventBody::Live { .. } => return None,
    };
    Some(WireEvent {
        cursor: event.cursor,
        body,
    })
}

impl From<WaitOutcome> for WireWaitOutcome {
    fn from(outcome: WaitOutcome) -> Self {
        let events = outcome.events.into_iter().filter_map(wire_event).collect();
        Self {
            events,
            next: outcome.next,
            snapshot: outcome.snapshot,
            turn_ended: outcome.turn_ended,
            timed_out: outcome.timed_out,
            has_more: outcome.has_more,
            missed_events: outcome.missed_events,
        }
    }
}

impl From<WireWaitOutcome> for WaitOutcome {
    fn from(outcome: WireWaitOutcome) -> Self {
        let events = outcome
            .events
            .into_iter()
            .map(|event| {
                let body = match event.body {
                    WireEventBody::Record { agent, record } => {
                        SessionEventBody::Record { agent, record }
                    }
                    WireEventBody::TurnStarted { agent, generation } => {
                        SessionEventBody::TurnStarted { agent, generation }
                    }
                    WireEventBody::TurnEnded {
                        agent,
                        outcome,
                        generation,
                    } => SessionEventBody::TurnEnded {
                        agent,
                        outcome,
                        generation,
                    },
                    WireEventBody::Ask { ask } => SessionEventBody::Ask { ask },
                    WireEventBody::AskClosed { id } => SessionEventBody::AskClosed { id },
                    WireEventBody::Closed => SessionEventBody::Closed,
                };
                SessionEvent {
                    cursor: event.cursor,
                    body,
                }
            })
            .collect();
        Self {
            events,
            next: outcome.next,
            snapshot: outcome.snapshot,
            turn_ended: outcome.turn_ended,
            timed_out: outcome.timed_out,
            has_more: outcome.has_more,
            missed_events: outcome.missed_events,
        }
    }
}

/// Start one session owner's listener and return it with its endpoint id.
///
/// The shared session directory serialises binding with a cooperative lock;
/// another owner starting at the same moment makes this wait briefly for its
/// turn instead of failing the session.
pub(super) async fn bind_listener() -> Result<(Listener, EndpointId), SessionError> {
    let directory = session_user_directory()
        .map_err(|error| SessionError::Io(format!("session IPC directory: {error}")))?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match Listener::bind(&directory) {
            Ok(listener) => {
                let endpoint = listener.endpoint().clone();
                return Ok((listener, endpoint));
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::AlreadyExists
                ) && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => {
                return Err(SessionError::Io(format!(
                    "bind session owner endpoint: {error}"
                )));
            }
        }
    }
}

/// Whether a status lets the owner linger: only `Idle` counts, so a session
/// with active background work (`Waiting`) keeps its owner alive.
pub(super) fn status_is_quiescent(status: &SessionStatus) -> bool {
    matches!(status, SessionStatus::Idle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_token_is_checked_before_deserializing_the_command() {
        let token = "00".repeat(32);
        let valid = format!(r#"{{"op":"snapshot","token":"{token}"}}"#);
        assert!(matches!(
            parse_request(valid.as_bytes(), &token),
            ParsedRequest::Request(IpcRequest::Snapshot { .. })
        ));
        let tokenless = r#"{"op":"snapshot"}"#;
        assert!(matches!(
            parse_request(tokenless.as_bytes(), &token),
            ParsedRequest::Unauthorized
        ));
        let wrong = format!(r#"{{"op":"snapshot","token":"{}"}}"#, "ff".repeat(32));
        assert!(matches!(
            parse_request(wrong.as_bytes(), &token),
            ParsedRequest::Unauthorized
        ));
        assert!(matches!(
            parse_request(b"not json", &token),
            ParsedRequest::Malformed
        ));
    }

    #[test]
    fn only_an_idle_session_lets_the_owner_linger() {
        assert!(status_is_quiescent(&SessionStatus::Idle));
        assert!(!status_is_quiescent(&SessionStatus::Waiting {
            on: vec!["background shell".to_string()],
        }));
        assert!(!status_is_quiescent(&SessionStatus::Running { turn: 1 }));
        assert!(!status_is_quiescent(&SessionStatus::Compacting));
        assert!(!status_is_quiescent(&SessionStatus::Cancelling));
    }

    #[test]
    fn dead_endpoint_errors_are_distinguished_from_transient_io() {
        for kind in [
            io::ErrorKind::NotFound,
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::NotConnected,
        ] {
            assert!(
                is_dead_endpoint(&io::Error::new(kind, "dead")),
                "{kind:?} must classify as a dead endpoint"
            );
        }
        for kind in [
            io::ErrorKind::TimedOut,
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::WouldBlock,
            io::ErrorKind::Other,
        ] {
            assert!(
                !is_dead_endpoint(&io::Error::new(kind, "transient")),
                "{kind:?} must not classify as a dead endpoint"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn macos_socket_path_stays_inside_sun_path() {
        const SUN_PATH_MAX_BYTES: usize = 104;
        let worst_uid = u32::MAX;
        let parent = macos_session_parent_for_uid(worst_uid);
        // macOS resolves `/tmp` to `/private/tmp`; measure that longer spelling
        // even when this test runs where `/tmp` is not a symlink.
        let canonical_tmp = if cfg!(target_os = "macos") {
            std::fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/private/tmp"))
        } else {
            PathBuf::from("/private/tmp")
        };
        let canonical_parent = canonical_tmp.join(parent.strip_prefix("/tmp").unwrap_or(&parent));
        let directory = canonical_parent.join(format!("hrdr-ipc-{worst_uid}"));
        let longest_socket = directory.join(format!("{}-{:032x}", u32::MAX, u128::MAX));
        assert!(
            longest_socket.as_os_str().len() < SUN_PATH_MAX_BYTES,
            "macOS socket path is {} bytes, over the {} byte sun_path limit: {}",
            longest_socket.as_os_str().len(),
            SUN_PATH_MAX_BYTES,
            longest_socket.display()
        );
    }
}
