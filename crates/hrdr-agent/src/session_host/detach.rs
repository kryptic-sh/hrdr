//! Spawn one detached session owner process.
//!
//! Unix detaches with `setsid()` in `pre_exec`; Windows uses
//! `CREATE_BREAKAWAY_FROM_JOB | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP`.
//! A Windows job that forbids breakaway fails with access denied and the
//! caller falls back to an in-process session host. The owner's stdin is the
//! handshake pipe for the request; stdout and stderr never touch the MCP
//! process's stdio pipes.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::{
    Child,
    Command,
    ExitStatus,
    Stdio,
};

/// Inputs for spawning one detached owner.
pub struct DetachSpec<'a> {
    /// The `hrdr` executable.
    pub program: &'a Path,
    /// Arguments, including any forwarded global config flags and
    /// `__session serve`.
    pub args: &'a [OsString],
    /// The serialized owner request written to the owner's stdin pipe.
    pub stdin_payload: &'a [u8],
}

/// Why a detached owner could not be spawned.
#[derive(Debug)]
pub enum DetachError {
    /// Windows refused `CREATE_BREAKAWAY_FROM_JOB`; fall back in-process.
    BreakawayForbidden(io::Error),
    /// Another spawn, pipe-write or I/O failure.
    Failed(io::Error),
}

impl std::fmt::Display for DetachError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BreakawayForbidden(error) | Self::Failed(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for DetachError {}

/// A spawned owner process, detached from the caller's session/process group.
pub struct DetachedOwner {
    child: Child,
}

impl DetachedOwner {
    /// The owner's process id.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Poll whether the owner has exited without blocking.
    ///
    /// # Errors
    ///
    /// Returns the wait error when the child status cannot be read.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    /// Stop the owner process.
    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Hand the child to a background reaper so an owner that exits while the
    /// MCP process is still alive does not stay a zombie. The reaper thread
    /// ends when the MCP process exits and never kills the owner.
    pub fn reap_in_background(self) {
        let mut child = self.child;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

/// Spawn `spec` detached, writing `spec.stdin_payload` to its stdin pipe.
///
/// # Errors
///
/// Returns [`DetachError::BreakawayForbidden`] on Windows when the caller's job
/// forbids breakaway, and [`DetachError::Failed`] for any other spawn failure.
pub fn spawn_detached(spec: DetachSpec<'_>) -> Result<DetachedOwner, DetachError> {
    let mut command = Command::new(spec.program);
    command.args(spec.args);
    command.env(crate::MCP_SESSION_ENV, "1");
    command.stdin(Stdio::piped());
    command.stdout(Stdio::null());
    command.stderr(Stdio::null());
    detach_command(&mut command);

    let mut child = command.spawn().map_err(|error| {
        #[cfg(windows)]
        if error.raw_os_error() == Some(5) {
            return DetachError::BreakawayForbidden(error);
        }
        DetachError::Failed(error)
    })?;
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write as _;
        if let Err(error) = stdin.write_all(spec.stdin_payload)
            && error.kind() != io::ErrorKind::BrokenPipe
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(DetachError::Failed(error));
        }
        // Dropping stdin closes the handshake pipe; the owner reads to EOF.
    }
    Ok(DetachedOwner { child })
}

#[cfg(unix)]
fn detach_command(command: &mut Command) {
    use std::os::unix::process::CommandExt as _;

    // SAFETY: `setsid` is async-signal-safe, takes no pointers and performs no
    // allocation; nothing else runs between fork and exec.
    unsafe {
        command.pre_exec(|| {
            // SAFETY: see above; setsid detaches the child into its own session.
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(windows)]
fn detach_command(command: &mut Command) {
    use std::os::windows::process::CommandExt as _;

    // Fixed Win32 ABI values, spelled locally so the cross-platform lint does
    // not depend on version-sensitive crate imports.
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB);
}

#[cfg(not(any(unix, windows)))]
fn detach_command(_command: &mut Command) {
    // No detach primitive on this platform; callers see the spawned process
    // share the parent's session.
}
