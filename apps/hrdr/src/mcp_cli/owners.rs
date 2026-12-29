//! Spawning detached session owners and attaching to them from `hrdr mcp`.

use std::ffi::OsString;
use std::path::Path;
use std::time::{
    Duration,
    Instant,
};

use hrdr_agent::session_host::{
    DetachError,
    DetachSpec,
    OwnerClient,
    OwnerRequest,
    find_owner_started_by,
    read_owner_record,
    reap_owner_descriptor,
    spawn_detached,
    take_owner_failure,
};
use hrdr_agent::{
    SessionError,
    SessionId,
};

const OWNER_READY_TIMEOUT: Duration = Duration::from_secs(30);
const OWNER_READY_POLL: Duration = Duration::from_millis(25);

/// What spawning a detached owner produced.
pub(crate) enum DetachedOutcome {
    /// The owner is running and this client holds its attachment.
    Attached(OwnerClient),
    /// Windows refused job breakaway; the caller should run the session
    /// in-process instead.
    FallbackInProcess,
}

/// Spawn `hrdr __session serve`, hand it `request` on stdin, wait for its
/// owner metadata record and attach.
///
/// # Errors
///
/// Returns the owner's own startup error when it fails before publishing a
/// record, or a transport error when it cannot be attached.
pub(crate) async fn spawn_owner(
    global_args: &[OsString],
    request: OwnerRequest,
    cwd: &Path,
    expected_id: Option<&SessionId>,
    linger_secs: u64,
) -> Result<DetachedOutcome, SessionError> {
    let program = hrdr_tools::resolve_current_exe()
        .map_err(|error| SessionError::Io(format!("resolve hrdr executable: {error}")))?;
    let mut args: Vec<OsString> = global_args.to_vec();
    args.push(OsString::from("__session"));
    args.push(OsString::from("serve"));
    args.push(OsString::from("--cwd"));
    args.push(cwd.as_os_str().to_os_string());
    args.push(OsString::from("--linger-secs"));
    args.push(OsString::from(linger_secs.to_string()));
    if let Some(id) = expected_id {
        args.push(OsString::from("--id"));
        args.push(OsString::from(id.as_str()));
    }
    let mut payload = serde_json::to_vec(&request)
        .map_err(|error| SessionError::Io(format!("encode owner request: {error}")))?;
    payload.push(b'\n');
    let mut child = match spawn_detached(DetachSpec {
        program: &program,
        args: &args,
        stdin_payload: &payload,
    }) {
        Ok(child) => child,
        Err(DetachError::BreakawayForbidden(_)) => return Ok(DetachedOutcome::FallbackInProcess),
        Err(DetachError::Failed(error)) => {
            return Err(SessionError::Io(format!(
                "spawn detached session owner: {error}"
            )));
        }
    };
    let pid = child.pid();
    let deadline = Instant::now() + OWNER_READY_TIMEOUT;
    loop {
        let descriptor = match expected_id {
            Some(id) => read_owner_record(cwd, id)
                .map_err(|error| SessionError::Io(format!("read owner record: {error}")))?
                .filter(|descriptor| descriptor.pid() == pid),
            None => find_owner_started_by(pid, cwd)
                .map_err(|error| SessionError::Io(format!("read owner record: {error}")))?,
        };
        if let Some(descriptor) = descriptor {
            match OwnerClient::attach(descriptor.clone()).await {
                Ok(client) => {
                    child.reap_in_background();
                    return Ok(DetachedOutcome::Attached(client));
                }
                Err(error) => {
                    reap_owner_descriptor(&descriptor);
                    child.kill();
                    return Err(error);
                }
            }
        }
        if let Some(status) = child
            .try_wait()
            .map_err(|error| SessionError::Io(format!("wait for session owner: {error}")))?
        {
            return Err(take_owner_failure(pid).unwrap_or_else(|| {
                SessionError::Io(format!(
                    "session owner exited before it was ready ({status})"
                ))
            }));
        }
        if Instant::now() >= deadline {
            child.kill();
            return Err(take_owner_failure(pid).unwrap_or_else(|| {
                SessionError::Io("timed out waiting for the session owner".to_string())
            }));
        }
        tokio::time::sleep(OWNER_READY_POLL).await;
    }
}
