//! The detached session owner: one `SessionHost` served over local IPC, owner
//! metadata discovery, stale-record reaping and the no-client linger shutdown.

use std::fmt;
use std::io::{
    self,
    Write,
};
use std::path::{
    Path,
    PathBuf,
};
use std::sync::Arc;
use std::sync::atomic::{
    AtomicBool,
    AtomicUsize,
    Ordering,
};
use std::time::{
    Duration,
    SystemTime,
    UNIX_EPOCH,
};

use hrdr_tools::local_ipc::EndpointId;
use hrdr_tools::mcp::protocol::generate_bearer_token;
use hrdr_tools::{
    Narrowing,
    ProcessLease,
    ProcessLiveness,
    current_process_lease,
    process_alive,
    process_lease_liveness,
};
use serde::{
    Deserialize,
    Serialize,
};
use tokio::sync::Notify;

use super::host::SessionHandle;
use super::ipc::{
    self,
    IpcRequest,
    IpcResponse,
    ParsedRequest,
};
use super::service::SessionService;
use super::types::{
    ResumeOptions,
    SessionError,
    SessionId,
    SessionServiceConfig,
    SessionSpec,
    TrustMode,
};

/// Environment override for the no-client linger window, in seconds.
pub const SESSION_LINGER_ENV: &str = "HRDR_SESSION_LINGER_SECS";
/// Default seconds a detached owner stays alive after its turn ends with no
/// attached client.
pub const DEFAULT_SESSION_LINGER_SECS: u64 = 60;

const OWNER_RECORD_VERSION: u32 = 1;
const READ_REQUEST_DEADLINE: Duration = Duration::from_secs(5);
const ACCEPT_POLL: Duration = Duration::from_millis(100);
/// Grace window before a dead owner's `fail-<pid>.json` startup error is
/// reaped as orphaned. Exceeds the frontend's 30-second ready timeout so an
/// `all_records` scan never deletes a failure record before
/// `take_owner_failure` reads it (Windows reports an exited child dead before
/// `try_wait`, and on Unix a concurrent scan can run between `try_wait` and
/// `take_owner_failure`).
pub(super) const STALE_FAILURE_AGE: Duration = Duration::from_secs(60);

/// The request a frontend hands a newly spawned owner over its stdin pipe.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum OwnerRequest {
    /// Start a new saved session.
    Start {
        /// The session specification.
        spec: SessionSpec,
        /// The frontend's trust decision for the session's working directory.
        trust: TrustMode,
        /// Effective per-session cost cap from the frontend.
        max_cost: Option<f64>,
    },
    /// Resume a saved session from disk.
    Resume {
        /// The session to resume.
        session_id: SessionId,
        /// The session's canonical working directory.
        cwd: PathBuf,
        /// Resume policy options.
        options: ResumeOptions,
        /// Effective per-session cost cap from the frontend.
        max_cost: Option<f64>,
    },
}

impl OwnerRequest {
    fn max_cost(&self) -> Option<f64> {
        match self {
            Self::Start { max_cost, .. } | Self::Resume { max_cost, .. } => *max_cost,
        }
    }

    /// The request working directory.
    pub fn cwd(&self) -> &Path {
        match self {
            Self::Start { spec, .. } => &spec.cwd,
            Self::Resume { cwd, .. } => cwd,
        }
    }

    /// The expected session id for a resume request, if any.
    pub fn session_id(&self) -> Option<&SessionId> {
        match self {
            Self::Start { .. } => None,
            Self::Resume { session_id, .. } => Some(session_id),
        }
    }

    /// The frontend's explicit trust decision for this request, when it carried
    /// one.
    pub fn trust_decision(&self) -> Option<TrustMode> {
        match self {
            Self::Start { trust, .. } => Some(*trust),
            Self::Resume { options, .. } => options.trust,
        }
    }
}

/// Published metadata for one live detached owner.
#[derive(Clone, Serialize, Deserialize)]
pub struct OwnerDescriptor {
    version: u32,
    cwd: PathBuf,
    session_id: SessionId,
    name: Option<String>,
    pub(super) endpoint: EndpointId,
    pub(super) token: String,
    pid: u32,
    created: Option<u64>,
    started_ms: i64,
    /// Whether the session runs read-only (read-only narrowing or a jailed
    /// policy), so it never conflicts with a write-capable session.
    #[serde(default)]
    read_only: bool,
}

impl fmt::Debug for OwnerDescriptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnerDescriptor")
            .field("cwd", &self.cwd)
            .field("session_id", &self.session_id)
            .field("name", &self.name)
            .field("pid", &self.pid)
            .field("started_ms", &self.started_ms)
            .finish_non_exhaustive()
    }
}

impl OwnerDescriptor {
    /// The session's normalized working directory.
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// The session's durable id.
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// The session's display name.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// The owner process id.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Unix milliseconds when the owner started.
    pub fn started_ms(&self) -> i64 {
        self.started_ms
    }

    /// Whether the owner's session is read-only (a read-only session may share
    /// a working directory with a write-capable session).
    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// Whether the owner process recorded by this descriptor is still live.
    pub fn is_live(&self) -> bool {
        let alive = match self.created {
            Some(created) => match process_lease_liveness(ProcessLease {
                pid: self.pid,
                created,
            }) {
                ProcessLiveness::Live => true,
                ProcessLiveness::Dead | ProcessLiveness::Replaced => false,
                ProcessLiveness::Unknown => process_alive(self.pid),
            },
            None => process_alive(self.pid),
        };
        alive && self.version == OWNER_RECORD_VERSION && self.pid != 0
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn owner_key(cwd: &Path, session_id: &SessionId) -> String {
    let normalized = crate::normalize_cwd(&cwd.display().to_string(), cfg!(windows)).into_owned();
    format!("{normalized}\0{}", session_id.as_str())
}

fn record_basename(cwd: &Path, session_id: &SessionId) -> String {
    let digest = hrdr_llm::sha256_hex(owner_key(cwd, session_id).as_bytes());
    format!("owner-{}.json", &digest[..32])
}

fn record_path(cwd: &Path, session_id: &SessionId) -> io::Result<PathBuf> {
    Ok(ipc::owner_directory()?.join(record_basename(cwd, session_id)))
}

fn failure_path(pid: u32) -> io::Result<PathBuf> {
    Ok(ipc::owner_directory()?.join(format!("fail-{pid}.json")))
}

fn write_private_atomic(directory: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let temporary = directory.join(format!(".{name}.{}.{unique}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        let target = directory.join(name);
        match std::fs::rename(&temporary, &target) {
            Ok(()) => Ok(()),
            Err(error) => {
                #[cfg(windows)]
                if target.exists() {
                    let _ = std::fs::remove_file(&target);
                    if std::fs::rename(&temporary, &target).is_ok() {
                        return Ok(());
                    }
                }
                Err(error)
            }
        }
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn read_private_file(path: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "insecure owner record",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no pointer arguments or preconditions.
        let uid = unsafe { libc::geteuid() };
        if metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "insecure owner record permissions",
            ));
        }
    }
    if metadata.len() > max_bytes as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "owner record too large",
        ));
    }
    let mut bytes = Vec::new();
    use std::io::Read as _;
    std::fs::File::open(path)?
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "owner record too large",
        ));
    }
    Ok(bytes)
}

fn valid_descriptor(descriptor: &OwnerDescriptor) -> bool {
    descriptor.version == OWNER_RECORD_VERSION
        && descriptor.pid != 0
        && descriptor.token.len() == 64
        && descriptor.session_id.as_str() != ""
}

fn read_record_file(path: &Path) -> Option<OwnerDescriptor> {
    let bytes = read_private_file(path, 64 * 1024).ok()?;
    let descriptor: OwnerDescriptor = serde_json::from_slice(&bytes).ok()?;
    valid_descriptor(&descriptor).then_some(descriptor)
}

fn publish_descriptor(descriptor: &OwnerDescriptor) -> io::Result<()> {
    let directory = ipc::owner_directory()?;
    let name = record_basename(&descriptor.cwd, &descriptor.session_id);
    let bytes = serde_json::to_vec(descriptor).map_err(io::Error::other)?;
    write_private_atomic(&directory, &name, &bytes)
}

fn remove_record_if_owned(descriptor: &OwnerDescriptor) {
    let Ok(path) = record_path(&descriptor.cwd, &descriptor.session_id) else {
        return;
    };
    let Some(current) = read_record_file(&path) else {
        let _ = std::fs::remove_file(path);
        return;
    };
    if current.pid == descriptor.pid && current.token == descriptor.token {
        let _ = std::fs::remove_file(path);
    }
}

/// Remove a descriptor record whose live check or IPC attach failed.
pub fn reap_owner_descriptor(descriptor: &OwnerDescriptor) {
    remove_record_if_owned(descriptor);
}

/// Read one owner record without judging whether its process is live.
///
/// # Errors
///
/// Returns an I/O error when the metadata directory cannot be opened.
pub fn read_owner_record(
    cwd: &Path,
    session_id: &SessionId,
) -> io::Result<Option<OwnerDescriptor>> {
    let path = record_path(cwd, session_id)?;
    match read_record_file(&path) {
        Some(descriptor) if descriptor.cwd == cwd && descriptor.session_id == *session_id => {
            Ok(Some(descriptor))
        }
        Some(_) => {
            let _ = std::fs::remove_file(path);
            Ok(None)
        }
        None => {
            if path.exists() {
                let _ = std::fs::remove_file(path);
            }
            Ok(None)
        }
    }
}

/// Find the live detached owner for `(cwd, session_id)`, reaping a dead
/// record when its process is gone.
///
/// # Errors
///
/// Returns an I/O error when the metadata directory cannot be opened.
pub fn find_live_owner(cwd: &Path, session_id: &SessionId) -> io::Result<Option<OwnerDescriptor>> {
    let Some(descriptor) = read_owner_record(cwd, session_id)? else {
        return Ok(None);
    };
    if descriptor.is_live() {
        return Ok(Some(descriptor));
    }
    reap_owner_descriptor(&descriptor);
    Ok(None)
}

fn failure_is_stale(path: &Path, now: SystemTime) -> bool {
    let Ok(modified) = std::fs::symlink_metadata(path).and_then(|meta| meta.modified()) else {
        return false;
    };
    now.duration_since(modified)
        .is_ok_and(|age| age >= STALE_FAILURE_AGE)
}

fn all_records() -> io::Result<Vec<(PathBuf, OwnerDescriptor)>> {
    all_records_at(SystemTime::now())
}

pub(super) fn all_records_at(now: SystemTime) -> io::Result<Vec<(PathBuf, OwnerDescriptor)>> {
    let directory = ipc::owner_directory()?;
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Ok(out);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if let Some(pid) = name
            .strip_prefix("fail-")
            .and_then(|name| name.strip_suffix(".json"))
            .and_then(|pid| pid.parse::<u32>().ok())
        {
            if failure_is_stale(&path, now) && !process_alive(pid) {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        if !name.starts_with("owner-") || !name.ends_with(".json") {
            continue;
        }
        match read_record_file(&path) {
            Some(descriptor) => out.push((path, descriptor)),
            None => {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    Ok(out)
}

/// Every live detached owner, optionally limited to one working directory.
pub fn list_live_owners(cwd: Option<&Path>) -> Vec<OwnerDescriptor> {
    let filter =
        cwd.map(|cwd| crate::normalize_cwd(&cwd.display().to_string(), cfg!(windows)).into_owned());
    let mut live = Vec::new();
    let Ok(records) = all_records() else {
        return live;
    };
    for (path, descriptor) in records {
        if !descriptor.is_live() {
            let _ = std::fs::remove_file(path);
            continue;
        }
        if let Some(filter) = &filter
            && crate::normalize_cwd(&descriptor.cwd.display().to_string(), cfg!(windows)).as_ref()
                != filter.as_str()
        {
            continue;
        }
        live.push(descriptor);
    }
    live
}

/// Find a newly started owner record created by process `pid` in `cwd`.
///
/// # Errors
///
/// Returns an I/O error when the metadata directory cannot be opened.
pub fn find_owner_started_by(pid: u32, cwd: &Path) -> io::Result<Option<OwnerDescriptor>> {
    let key = crate::normalize_cwd(&cwd.display().to_string(), cfg!(windows)).into_owned();
    let Ok(records) = all_records() else {
        return Ok(None);
    };
    for (_, descriptor) in records {
        if descriptor.pid != pid || !descriptor.is_live() {
            continue;
        }
        if crate::normalize_cwd(&descriptor.cwd.display().to_string(), cfg!(windows)) == key {
            return Ok(Some(descriptor));
        }
    }
    Ok(None)
}

/// Record a startup failure so the spawning frontend can report the exact
/// seam error instead of only seeing the child exit status.
pub fn write_owner_failure(pid: u32, error: &SessionError) {
    let Ok(directory) = ipc::owner_directory() else {
        return;
    };
    let Ok(bytes) = serde_json::to_vec(error) else {
        return;
    };
    let _ = write_private_atomic(&directory, &format!("fail-{pid}.json"), &bytes);
}

/// Read and remove the startup failure recorded for `pid`, when any.
pub fn take_owner_failure(pid: u32) -> Option<SessionError> {
    let path = failure_path(pid).ok()?;
    let bytes = read_private_file(&path, 64 * 1024).ok()?;
    let _ = std::fs::remove_file(&path);
    serde_json::from_slice(&bytes).ok()
}

struct OwnerContext {
    handle: SessionHandle,
    token: String,
    descriptor: OwnerDescriptor,
    attached: AtomicUsize,
    active: AtomicUsize,
    shutdown: AtomicBool,
    notify: Notify,
}

impl OwnerContext {
    fn finish_request(&self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
        self.notify.notify_waiters();
    }

    fn signal_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }
}

struct ActiveGuard<'a>(&'a OwnerContext);

impl<'a> ActiveGuard<'a> {
    fn new(context: &'a OwnerContext) -> Self {
        context.active.fetch_add(1, Ordering::AcqRel);
        Self(context)
    }
}

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.finish_request();
    }
}

async fn handle_connection(
    connection: hrdr_tools::local_ipc::Connection,
    context: Arc<OwnerContext>,
) {
    let active = ActiveGuard::new(&context);
    let mut connection = connection;
    let bytes = match connection
        .read_frame_bounded(
            READ_REQUEST_DEADLINE,
            hrdr_tools::mcp::protocol::MAX_MCP_MESSAGE_BYTES,
        )
        .await
    {
        Ok(bytes) => bytes,
        Err(_) => return,
    };
    let request = match ipc::parse_request(&bytes, &context.token) {
        ParsedRequest::Request(request) => request,
        ParsedRequest::Unauthorized => {
            let response = IpcResponse::Error {
                error: SessionError::Refused("unauthorized session owner request".to_string()),
            };
            let _ = ipc::write_response(&mut connection, &response).await;
            return;
        }
        ParsedRequest::Malformed => {
            let response = IpcResponse::Error {
                error: SessionError::Refused("invalid session owner request".to_string()),
            };
            let _ = ipc::write_response(&mut connection, &response).await;
            return;
        }
    };
    match request {
        IpcRequest::Attach { .. } => {
            let response = IpcResponse::Attached {
                snapshot: context.handle.snapshot(),
            };
            context.attached.fetch_add(1, Ordering::AcqRel);
            if ipc::write_response(&mut connection, &response)
                .await
                .is_err()
            {
                context.attached.fetch_sub(1, Ordering::AcqRel);
                return;
            }
            drop(active);
            context.notify.notify_waiters();
            ipc::hold_attachment(&mut connection).await;
            context.attached.fetch_sub(1, Ordering::AcqRel);
            context.notify.notify_waiters();
        }
        IpcRequest::Close { .. } => {
            let result = context.handle.close().await;
            remove_record_if_owned(&context.descriptor);
            let response = match result {
                Ok(notes) => IpcResponse::Closed { notes },
                Err(error) => IpcResponse::Error { error },
            };
            let _ = ipc::write_response(&mut connection, &response).await;
            context.signal_shutdown();
        }
        other => {
            let response = handle_request(&context, other).await;
            let _ = ipc::write_response(&mut connection, &response).await;
        }
    }
}

async fn handle_request(context: &OwnerContext, request: IpcRequest) -> IpcResponse {
    match request {
        IpcRequest::Ping { .. } => IpcResponse::Pong {
            snapshot: context.handle.snapshot(),
        },
        IpcRequest::Snapshot { .. } => IpcResponse::Snapshot {
            snapshot: context.handle.snapshot(),
        },
        IpcRequest::Command { command, .. } => match context.handle.command(command.into()).await {
            Ok(ack) => IpcResponse::Ack { ack: (&ack).into() },
            Err(error) => IpcResponse::Error { error },
        },
        IpcRequest::Wait {
            from, timeout_ms, ..
        } => match context
            .handle
            .wait(from, Duration::from_millis(timeout_ms))
            .await
        {
            Ok(page) => IpcResponse::Page { page: page.into() },
            Err(error) => IpcResponse::Error { error },
        },
        IpcRequest::Report { from, .. } => IpcResponse::Report {
            report: context.handle.report(from),
        },
        IpcRequest::Attach { .. } | IpcRequest::Close { .. } => IpcResponse::Error {
            error: SessionError::Refused("unexpected session owner request".to_string()),
        },
    }
}

/// Run one detached owner until `session_close` or the no-client linger window
/// expires, then close its host, release `SessionLock` and remove its endpoint.
///
/// # Errors
///
/// Returns the seam error when starting/resuming the session fails, and a close
/// error when the final save fails.
pub async fn run_owner(
    mut config: SessionServiceConfig,
    request: OwnerRequest,
    linger: Duration,
) -> Result<(), SessionError> {
    config.config.max_cost = request.max_cost();
    config.config.narrowing = config.config.narrowing.merge(Narrowing {
        no_messaging: true,
        ..Default::default()
    });
    // The frontend already decided trust for this session (e.g. `--trust` in
    // the MCP process, which a freshly spawned owner does not inherit). Record
    // it for this owner process so resume's canonical-cwd trust check accepts
    // the same directory; a tampered session file pointing elsewhere is still
    // rejected by `resume`.
    if matches!(request.trust_decision(), Some(TrustMode::Trusted)) {
        crate::trust::trust_for_process(request.cwd());
    }
    let service = SessionService::new(config);
    let handle = match &request {
        OwnerRequest::Start { spec, trust, .. } => {
            service.start_with_trust(spec.clone(), *trust).await?
        }
        OwnerRequest::Resume {
            session_id,
            cwd,
            options,
            ..
        } => service.resume(session_id, cwd, options.clone()).await?,
    };
    let snapshot = handle.snapshot();
    let cwd = std::fs::canonicalize(&snapshot.cwd).unwrap_or(snapshot.cwd);
    let (mut listener, endpoint) = ipc::bind_listener().await?;
    let token = generate_bearer_token();
    let descriptor = OwnerDescriptor {
        version: OWNER_RECORD_VERSION,
        cwd,
        session_id: snapshot.id,
        name: Some(handle.name()),
        endpoint,
        token,
        pid: std::process::id(),
        created: current_process_lease().map(|lease| lease.created),
        started_ms: now_ms(),
        read_only: snapshot.policy.read_only,
    };
    if let Err(error) = publish_descriptor(&descriptor) {
        let _ = listener.close();
        return Err(SessionError::Io(format!(
            "publish session owner record: {error}"
        )));
    }
    let context = Arc::new(OwnerContext {
        handle: handle.clone(),
        token: descriptor.token.clone(),
        descriptor: descriptor.clone(),
        attached: AtomicUsize::new(0),
        active: AtomicUsize::new(0),
        shutdown: AtomicBool::new(false),
        notify: Notify::new(),
    });
    let mut linger_deadline: Option<tokio::time::Instant> = None;
    loop {
        if context.shutdown.load(Ordering::Acquire) {
            break;
        }
        let status = handle.snapshot().status;
        let quiescent = ipc::status_is_quiescent(&status);
        let attached = context.attached.load(Ordering::Acquire);
        let active = context.active.load(Ordering::Acquire);
        if quiescent && attached == 0 && active == 0 {
            let deadline =
                *linger_deadline.get_or_insert_with(|| tokio::time::Instant::now() + linger);
            if tokio::time::Instant::now() >= deadline {
                break;
            }
        } else {
            linger_deadline = None;
        }
        tokio::select! {
            biased;
            _ = context.notify.notified() => {}
            accepted = listener.accept(ACCEPT_POLL) => {
                match accepted {
                    Ok(connection) => {
                        let context = Arc::clone(&context);
                        tokio::spawn(async move {
                            handle_connection(connection, context).await;
                        });
                    }
                    Err(error) if error.kind() == io::ErrorKind::TimedOut => {}
                    Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                        break;
                    }
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            }
        }
    }
    let close_result = handle.close().await;
    remove_record_if_owned(&descriptor);
    let _ = listener.close();
    close_result.map(|_| ())
}

/// Resolve the owner's linger window from its CLI flag or environment.
pub fn resolve_linger(flag_secs: Option<u64>) -> Duration {
    let secs = flag_secs
        .or_else(|| {
            std::env::var(SESSION_LINGER_ENV)
                .ok()
                .and_then(|value| value.trim().parse::<u64>().ok())
        })
        .unwrap_or(DEFAULT_SESSION_LINGER_SECS);
    Duration::from_secs(secs)
}

/// Read the owner request written on the owner's stdin pipe.
///
/// # Errors
///
/// Returns an error when stdin is empty, oversized or not a valid request.
pub async fn read_owner_request() -> Result<OwnerRequest, SessionError> {
    let mut reader = tokio::io::BufReader::new(tokio::io::stdin());
    let line = hrdr_tools::mcp::protocol::read_bounded_line(
        &mut reader,
        hrdr_tools::mcp::protocol::MAX_MCP_MESSAGE_BYTES,
    )
    .await
    .map_err(|error| SessionError::Io(format!("read owner request: {error}")))?;
    let text = match line {
        hrdr_tools::mcp::protocol::LineRead::Line(line) => line,
        hrdr_tools::mcp::protocol::LineRead::Eof => {
            return Err(SessionError::Io("empty owner request".to_string()));
        }
        hrdr_tools::mcp::protocol::LineRead::TooLong => {
            return Err(SessionError::Io("owner request too large".to_string()));
        }
    };
    serde_json::from_str(text.trim())
        .map_err(|error| SessionError::Config(format!("invalid owner request: {error}")))
}
