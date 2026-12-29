//! Spawning detached session owners and attaching to them from `hrdr mcp`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hrdr_agent::session_host::{
    DetachError, DetachSpec, OwnerClient, OwnerRequest, find_owner_started_by, read_owner_record,
    reap_owner_descriptor, spawn_detached, take_owner_failure,
};
use hrdr_agent::{SessionError, SessionId};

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

/// The suffix the Linux kernel appends to `/proc/self/exe` once the binary is
/// unlinked or replaced while this process keeps mapping it.
#[cfg(target_os = "linux")]
const DELETED_EXE_SUFFIX: &[u8] = b" (deleted)";

/// Resolve the executable that `spawn_owner` spawns.
///
/// On Linux, replacing the binary in place while a long-lived `hrdr mcp`
/// server runs (a `cargo install`, a package upgrade) leaves
/// [`std::env::current_exe`] returning `/path/to/hrdr (deleted)`, and spawning
/// that path fails with `ENOENT`. When the literal path does not exist and the
/// path with the suffix stripped does, the stripped path is returned so the
/// owner starts from the replaced binary at its install location. A real file
/// whose name ends in ` (deleted)` is left alone.
///
/// # Errors
///
/// Returns whatever [`std::env::current_exe`] returns when it cannot resolve
/// this process's executable.
fn resolve_owner_program() -> std::io::Result<PathBuf> {
    std::env::current_exe().map(resolve_deleted_exe)
}

#[cfg(target_os = "linux")]
fn resolve_deleted_exe(program: PathBuf) -> PathBuf {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let bytes = program.as_os_str().as_bytes();
    let Some(stripped) = bytes.strip_suffix(DELETED_EXE_SUFFIX) else {
        return program;
    };
    // Only trust the suffix when the literal path is gone: a binary whose own
    // name ends in " (deleted)" must not be redirected to another file.
    if program.exists() {
        return program;
    }
    let candidate = PathBuf::from(OsString::from_vec(stripped.to_vec()));
    if candidate.is_file() {
        candidate
    } else {
        program
    }
}

#[cfg(not(target_os = "linux"))]
fn resolve_deleted_exe(program: PathBuf) -> PathBuf {
    program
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
    let program = resolve_owner_program()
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

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(path: &Path) {
        std::fs::write(path, b"binary").expect("write test file");
    }

    #[test]
    fn an_existing_path_is_returned_unchanged() {
        let dir = tempfile::tempdir().expect("temp dir");
        let program = dir.path().join("hrdr");
        touch(&program);
        assert_eq!(resolve_deleted_exe(program.clone()), program);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_deleted_suffix_resolves_to_the_replaced_binary() {
        use std::ffi::OsString;
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let dir = tempfile::tempdir().expect("temp dir");
        let real = dir.path().join("hrdr");
        touch(&real);
        let mut deleted = OsString::from_vec(real.as_os_str().as_bytes().to_vec());
        deleted.push(" (deleted)");
        let deleted = PathBuf::from(deleted);

        assert_eq!(resolve_deleted_exe(deleted), real);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_literal_deleted_file_is_kept() {
        let dir = tempfile::tempdir().expect("temp dir");
        let literal = dir.path().join("hrdr (deleted)");
        touch(&literal);
        let real = dir.path().join("hrdr");
        touch(&real);

        assert_eq!(resolve_deleted_exe(literal.clone()), literal);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_deleted_suffix_without_the_stripped_file_falls_back() {
        let dir = tempfile::tempdir().expect("temp dir");
        let deleted = dir.path().join("hrdr (deleted)");

        assert_eq!(resolve_deleted_exe(deleted.clone()), deleted);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_non_utf8_deleted_suffix_resolves_to_the_replaced_binary() {
        use std::ffi::OsString;
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let dir = tempfile::tempdir().expect("temp dir");
        let real = dir.path().join(OsString::from_vec(b"h\xFFrdr".to_vec()));
        touch(&real);
        let mut deleted = OsString::from_vec(real.as_os_str().as_bytes().to_vec());
        deleted.push(" (deleted)");
        let deleted = PathBuf::from(deleted);

        assert_eq!(resolve_deleted_exe(deleted), real);
    }
}
