//! Kill the whole process *tree*, not just the direct child.
//!
//! Every subprocess this crate spawns is started with `kill_on_drop(true)`
//! and, on the explicit kill paths (timeout, cancel), an extra kill call.
//! Both of those act on the single pid tokio spawned — the shell leader.
//! That is not enough: `bash -c "npm run dev"` forks `node`, and killing only
//! `bash` leaves `node` running (holding its port) forever. "Esc stops
//! everything" needs to mean everything.
//!
//! The fix is platform-specific, but both cover the two paths that matter — an
//! *explicit* kill (timeout/overflow) and a *dropped* future (Esc-cancelled
//! turn, LSP registry teardown):
//!
//! * **Unix** — [`configure`] puts the child in a *new process group* of its
//!   own (`pgid == pid`) before it is spawned. [`ProcessGroup::kill`] signals
//!   the *negative* pid — the whole group — which reaches every descendant that
//!   hasn't itself broken out of the group (e.g. with its own `setsid`). The
//!   guard also carries the pgid and its `Drop` repeats that group-kill, so a
//!   future being torn down without an explicit kill (the Esc/cancel path, which
//!   `handle.abort()`s the turn and drops its locals) still takes the tree down
//!   — not just the leader that `kill_on_drop` reaps.
//! * **Windows** — there is no process-group equivalent, so each child is
//!   assigned to a Windows *Job Object* carrying
//!   `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`: every process in the job (and
//!   anything it spawns, unless that child opts out with
//!   `CREATE_BREAKAWAY_FROM_JOB`) is terminated the moment the job is
//!   explicitly terminated *or* its last handle is closed — so dropping the
//!   [`ProcessGroup`] guard kills the tree too. A `taskkill /T /F` shell-out was
//!   the other option; a Job Object was chosen because it doesn't spawn yet
//!   another process to do the killing.
//!
//! On Windows the job can only be assigned once the child exists, so the child
//! is spawned suspended ([`configure`]), assigned, then resumed
//! ([`ProcessGroup::attach`]) — nothing it starts can be created outside the
//! job. Unix needs none of that: `process_group(0)` is applied pre-exec,
//! atomically with the spawn.

use std::ffi::{
    OsStr,
    OsString,
};
use std::io;
use std::path::{
    Path,
    PathBuf,
};
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;

/// The suffix the Linux kernel appends to `/proc/self/exe` once the binary is
/// unlinked or replaced while this process keeps mapping it.
#[cfg(target_os = "linux")]
const DELETED_EXE_SUFFIX: &[u8] = b" (deleted)";

/// Resolve this process's executable, unwrapping the Linux ` (deleted)` suffix.
///
/// On Linux, replacing the binary in place while a long-lived process runs (a
/// `cargo install`, a package upgrade) leaves [`std::env::current_exe`]
/// returning `/path/to/hrdr (deleted)`, and spawning that path fails with
/// `ENOENT`. When the literal path does not exist and the path with the suffix
/// stripped does, the stripped path is returned so a child starts from the
/// replaced binary at its install location. A real file whose name ends in
/// ` (deleted)` is left alone.
///
/// # Errors
///
/// Returns whatever [`std::env::current_exe`] returns when it cannot resolve
/// this process's executable.
pub fn resolve_current_exe() -> io::Result<PathBuf> {
    std::env::current_exe().map(resolve_deleted_exe)
}

#[cfg(target_os = "linux")]
fn resolve_deleted_exe(program: PathBuf) -> PathBuf {
    use std::os::unix::ffi::{
        OsStrExt,
        OsStringExt,
    };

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

/// The program to hand `Command::new` for a configured program name: a bare name
/// resolved through the **absolute** entries of `PATH` (the child's own `PATH`
/// when `path` overrides it), a path with a separator passed through as given,
/// or `None` when nothing searched provides it.
///
/// `Command::new("name")` is not a `PATH` search on Windows. std looks in the
/// application's directory and in System32 and the Windows directory *before*
/// `PATH`, and tries a name without an extension only as `name.exe`. So `bash`
/// meant System32's WSL launcher even with Git Bash first on `PATH`, and a Node
/// shim — `npx.cmd`, `typescript-language-server.cmd` — could not be started at
/// all. `which` walks `PATH` in order with `PATHEXT`, and std runs a resolved
/// `.cmd`/`.bat` through `cmd.exe` with its own argument escaping.
///
/// A path with a separator is passed through unchanged, and a name nothing on
/// the searched directories provides is `None` — a bare name handed to
/// `Command::new` would make the OS search `PATH` itself, relative entries
/// included. A relative path with a separator is interpreted by the spawn
/// against the child's working directory on Unix but against hrdr's own working
/// directory on Windows, so a spawn site that sets another working directory
/// makes it absolute against that directory first through [`program_path`] (the
/// LSP registry and the ACP client both do).
/// Spawn sites use this; programs hrdr starts go through it.
///
/// **Only absolute `PATH` entries are searched.** A relative entry (`.`,
/// `node_modules/.bin`, an empty item) resolves against hrdr's own working
/// directory — the open folder, which may be an untrusted checkout — so a
/// program found only through one is "not found". A leading `~` is expanded
/// against the home directory before that check, so `~/bin` still works. When
/// `PATH` is unset on Unix the lookup searches the fixed absolute system
/// directories (`UNIX_SYSTEM_SEARCH_DIRS`) so the system shell stays available.
/// On Windows, an extensionless name is also tried as `<name>.exe`; when `PATH`
/// does not provide a bare name, the lookup then tries the system directory
/// (`System32`) and the Windows directory, derived from an absolute `SystemRoot`
/// — never the current directory and never hrdr.exe's own folder. When `path`
/// overrides the inherited `PATH`, the lookup searches the override's absolute
/// entries, then those system directories, then the absolute entries of the
/// inherited `PATH`. The `PATH` a child process receives is untouched.
pub fn find_program(program: &str, path: Option<&OsStr>) -> Option<OsString> {
    if std::path::Path::new(program).components().count() != 1 {
        return Some(program.into());
    }
    #[cfg(windows)]
    {
        let inherited = std::env::var_os("PATH");
        let system_root = std::env::var_os("SystemRoot");
        windows_find_program(program, path, inherited.as_deref(), system_root.as_deref())
    }
    #[cfg(not(windows))]
    {
        let search = path
            .map(OsStr::to_os_string)
            .or_else(|| std::env::var_os("PATH"));
        find_in_search(program, search)
    }
}

/// A bare `program` looked up in the absolute entries of `path` alone: no
/// system directory fallback and no inherited `PATH` (which [`find_program`]
/// searches last on Windows for a `PATH` override). `None` when `program` is
/// not a single path component, when `path` has no absolute entry, or none of
/// them provides the name.
pub fn find_program_in_path(program: &str, path: &OsStr) -> Option<OsString> {
    if std::path::Path::new(program).components().count() != 1 {
        return None;
    }
    let filtered = absolute_path(path)?;
    #[cfg(windows)]
    {
        which_lookup_with_exe(program, &filtered)
    }
    #[cfg(not(windows))]
    {
        which_lookup(program, &filtered)
    }
}

/// A configured program given as a path (has a separator), made absolute against
/// `dir` when it is relative — the directory a spawn site will run it in — so
/// the availability check and the spawn agree on every OS: Windows resolves a
/// relative `Command::new` program against hrdr's own working directory, not
/// the child's `current_dir`. A bare name is returned as it is for
/// [`find_program`].
pub fn program_path(program: &str, dir: &Path) -> PathBuf {
    let path = Path::new(program);
    if path.components().count() > 1 && !path.is_absolute() {
        dir.join(path)
    } else {
        path.to_path_buf()
    }
}

/// The program to hand `Command::new` for a configured program path: a bare
/// name resolved through [`find_program`] with `path` (the child's own `PATH`
/// when it overrides the inherited one), a path passed through as it is, and a
/// bare name that is not valid UTF-8 is `None` (not found).
pub fn program_from_path(program: &Path, path: Option<&OsStr>) -> Option<PathBuf> {
    if program.components().count() == 1 {
        program
            .to_str()
            .and_then(|name| find_program(name, path))
            .map(PathBuf::from)
    } else {
        Some(program.to_path_buf())
    }
}

/// The program to hand `Command::new` for a configured program name: a bare
/// name resolved through [`find_program`] with `path`, a path made absolute
/// against `dir` (the child's working directory) through [`program_path`], and
/// `None` when a bare name is not found.
pub fn spawn_program(command: &str, dir: &Path, path: Option<&OsStr>) -> Option<OsString> {
    program_from_path(&program_path(command, dir), path).map(PathBuf::into_os_string)
}

/// The `PATH` a child's extra environment sets: the last entry whose key is
/// `PATH` (its case ignored on Windows), or `None` when none overrides the
/// inherited one.
pub fn env_path<'a>(env: impl IntoIterator<Item = (&'a str, &'a str)>) -> Option<&'a str> {
    let matches = |key: &str| {
        if cfg!(windows) {
            key.eq_ignore_ascii_case("PATH")
        } else {
            key == "PATH"
        }
    };
    let mut path = None;
    for (key, value) in env {
        if matches(key) {
            path = Some(value);
        }
    }
    path
}

/// The fixed absolute directories searched for a bare name when `PATH` is unset
/// on Unix: the standard system locations, so a shell and the core utilities
/// remain available.
#[cfg(unix)]
const UNIX_SYSTEM_SEARCH_DIRS: &[&str] = &[
    "/usr/local/sbin",
    "/usr/local/bin",
    "/usr/sbin",
    "/usr/bin",
    "/sbin",
    "/bin",
];

/// `program` looked up in `search`'s absolute entries, or in the fixed Unix
/// system directories when `search` is `None` (an unset `PATH`).
#[cfg(not(windows))]
fn find_in_search(program: &str, search: Option<OsString>) -> Option<OsString> {
    let filtered = match search {
        Some(search) => absolute_path(&search)?,
        None => default_system_search_path()?,
    };
    which_lookup(program, &filtered)
}

fn which_lookup(program: &str, search: &OsStr) -> Option<OsString> {
    which::which_in_global(program, Some(search))
        .ok()
        .and_then(|mut found| found.next())
        .map(OsString::from)
}

/// The Windows bare-name lookup: the child's `PATH` override when there is one
/// (else the inherited `PATH`), then the system directories under `system_root`,
/// then — only when an override was given — the absolute entries of the
/// inherited `PATH`. Pure over its inputs so the order is tested on every OS.
#[cfg(any(windows, test))]
fn windows_find_program(
    program: &str,
    override_path: Option<&OsStr>,
    inherited_path: Option<&OsStr>,
    system_root: Option<&OsStr>,
) -> Option<OsString> {
    let primary = override_path.or(inherited_path);
    search_absolute(program, primary)
        .or_else(|| windows_fallback_lookup(program, system_root))
        .or_else(|| {
            override_path
                .and(inherited_path)
                .and_then(|inherited| search_absolute(program, Some(inherited)))
        })
}

/// `program` in the absolute entries of `search`, trying `<program>.exe` too
/// when the name has no extension: std appends `.exe` on Windows even when
/// `PATHEXT` is unset, which `which` does not.
#[cfg(any(windows, test))]
fn search_absolute(program: &str, search: Option<&OsStr>) -> Option<OsString> {
    let filtered = absolute_path(search?)?;
    which_lookup_with_exe(program, &filtered)
}

/// The name tried after `program` itself: `<program>.exe` when the name has no
/// extension (std appends `.exe` on Windows even when `PATHEXT` is unset, which
/// `which` does not).
#[cfg(any(windows, test))]
fn exe_extension_fallback(program: &str) -> Option<String> {
    if Path::new(program).extension().is_none() {
        Some(format!("{program}.exe"))
    } else {
        None
    }
}

/// `program`, or `<program>.exe` when the name has no extension.
#[cfg(any(windows, test))]
fn which_lookup_with_exe(program: &str, search: &OsStr) -> Option<OsString> {
    which_lookup(program, search)
        .or_else(|| exe_extension_fallback(program).and_then(|name| which_lookup(&name, search)))
}

#[cfg(unix)]
fn default_system_search_path() -> Option<OsString> {
    let entries: Vec<&OsStr> = UNIX_SYSTEM_SEARCH_DIRS.iter().map(OsStr::new).collect();
    std::env::join_paths(entries).ok()
}

#[cfg(not(any(unix, windows)))]
fn default_system_search_path() -> Option<OsString> {
    None
}

/// The absolute directories a Windows bare-name lookup falls back to when
/// `PATH` does not provide the name: the system directory (`System32`) and then
/// the Windows directory, both under `system_root`. Empty when `system_root` is
/// absent, empty, or relative — a relative `SystemRoot` would resolve against
/// the current directory.
#[cfg(any(windows, test))]
fn windows_search_dirs(system_root: Option<&OsStr>) -> Vec<PathBuf> {
    let Some(root) = system_root.map(Path::new).filter(|root| root.is_absolute()) else {
        return Vec::new();
    };
    vec![root.join("System32"), root.to_path_buf()]
}

/// `program` looked up in [`windows_search_dirs`]; pure over its inputs so the
/// fallback is tested on every OS.
#[cfg(any(windows, test))]
fn windows_fallback_lookup(program: &str, system_root: Option<&OsStr>) -> Option<OsString> {
    let dirs = windows_search_dirs(system_root);
    if dirs.is_empty() {
        return None;
    }
    let joined = std::env::join_paths(dirs).ok()?;
    which_lookup_with_exe(program, &joined)
}

/// The absolute entries of a `PATH`-style list, joined for a search; `None`
/// when none remain. A leading `~` is expanded to the home directory first, so
/// a `~/bin` entry is absolute rather than dropped.
pub(crate) fn absolute_path(search: &OsStr) -> Option<OsString> {
    let entries: Vec<PathBuf> = std::env::split_paths(search)
        .map(expand_tilde)
        .filter(|entry| entry.is_absolute())
        .collect();
    if entries.is_empty() {
        return None;
    }
    std::env::join_paths(entries).ok()
}

/// Replace a leading `~` component with the home directory, the expansion the
/// `which` crate performed on each `PATH` entry before filtering:
/// `std::env::home_dir()`, which finds the home directory without `$HOME` on
/// Unix and does not prefer `$HOME` on Windows.
fn expand_tilde(entry: PathBuf) -> PathBuf {
    let mut components = entry.components();
    if matches!(
        components.next(),
        Some(std::path::Component::Normal(part)) if part == "~"
    ) && let Some(home) = std::env::home_dir()
    {
        let mut expanded = home;
        expanded.extend(components);
        return expanded;
    }
    entry
}

/// Bounded, argv-only runner for the update diagnostic's Git probes.
///
/// It never invokes a shell, inherits no stdin, captures both streams concurrently
/// up to `OUTPUT_LIMIT`, and kills/reaps the process tree when the deadline expires.
pub struct CommandRunner {
    /// The resolved program, or `None` when a bare name is not found on an
    /// absolute `PATH` entry (or is not valid UTF-8) — never a bare fallback,
    /// which the OS would search again including relative entries.
    program: Option<PathBuf>,
    timeout: Duration,
    environment: CommandEnvironment,
}

#[derive(Clone, Copy)]
pub enum CommandEnvironment {
    Inherit,
    Git,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandRunKind {
    Completed,
    SpawnFailed,
    TimedOut,
    OutputOverflow,
}

#[derive(Debug)]
pub struct CommandRun {
    pub kind: CommandRunKind,
    pub status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl CommandRunner {
    pub const OUTPUT_LIMIT: usize = 16 * 1024;

    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self::with_environment(program, CommandEnvironment::Inherit)
    }

    pub fn git(program: impl Into<PathBuf>) -> Self {
        Self::with_environment(program, CommandEnvironment::Git)
    }

    fn with_environment(program: impl Into<PathBuf>, environment: CommandEnvironment) -> Self {
        let program = program.into();
        let program = program_from_path(&program, None);
        Self {
            program,
            timeout: Duration::from_secs(5),
            environment,
        }
    }

    #[cfg(test)]
    pub fn with_timeout(program: impl Into<PathBuf>, timeout: Duration) -> Self {
        let mut runner = Self::new(program);
        runner.timeout = timeout;
        runner
    }

    pub async fn run(&self, cwd: &Path, args: &[&str]) -> CommandRun {
        let Some(program) = &self.program else {
            return CommandRun {
                kind: CommandRunKind::SpawnFailed,
                status: None,
                stdout: Vec::new(),
                stderr: Vec::new(),
            };
        };
        let mut command = Command::new(program);
        command
            .current_dir(cwd)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        if matches!(self.environment, CommandEnvironment::Git) {
            sanitize_git_environment(&mut command);
        }
        let Ok((mut child, mut group)) = spawn_group(&mut command) else {
            return CommandRun {
                kind: CommandRunKind::SpawnFailed,
                status: None,
                stdout: Vec::new(),
                stderr: Vec::new(),
            };
        };
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let (read_tx, mut read_rx) = tokio::sync::mpsc::unbounded_channel();
        let stdout_task = tokio::spawn({
            let read_tx = read_tx.clone();
            async move {
                let _ = read_tx.send((Stream::Stdout, read_limited(stdout).await));
            }
        });
        let stderr_task = tokio::spawn(async move {
            let _ = read_tx.send((Stream::Stderr, read_limited(stderr).await));
        });

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut status = None;
        let mut pending_reads = 2;
        let deadline = tokio::time::sleep(self.timeout);
        tokio::pin!(deadline);
        let outcome = loop {
            if status.is_some() && pending_reads == 0 {
                break RunOutcome::Completed;
            }
            tokio::select! {
                wait = child.wait(), if status.is_none() => match wait {
                    Ok(child_status) => status = Some(child_status),
                    Err(_) => break RunOutcome::Failed,
                },
                read = read_rx.recv(), if pending_reads > 0 => match read {
                    Some((stream, (output, overflow))) => {
                        match stream {
                            Stream::Stdout => stdout = output,
                            Stream::Stderr => stderr = output,
                        }
                        pending_reads -= 1;
                        if overflow {
                            break RunOutcome::OutputOverflow;
                        }
                    }
                    None => break RunOutcome::OutputOverflow,
                },
                _ = &mut deadline => {
                    break RunOutcome::TimedOut;
                }
            }
        };

        if outcome == RunOutcome::Completed {
            group.release();
        } else {
            group.kill();
            let _ = child.kill().await;
            let _ = child.wait().await;
            stdout_task.abort();
            stderr_task.abort();
        }
        let _ = stdout_task.await;
        let _ = stderr_task.await;

        let kind = match outcome {
            RunOutcome::Completed => CommandRunKind::Completed,
            RunOutcome::TimedOut | RunOutcome::Failed => CommandRunKind::TimedOut,
            RunOutcome::OutputOverflow => CommandRunKind::OutputOverflow,
        };
        CommandRun {
            kind,
            status: status.and_then(|status| status.code()),
            stdout,
            stderr,
        }
    }
}

/// Remove inherited Git variables that can redirect a probe outside `cwd` or
/// inject configuration. Other environment variables, including `PATH` and
/// authentication variables, remain inherited.
fn sanitize_git_environment(command: &mut Command) {
    for (key, _) in std::env::vars_os() {
        let key = key.to_string_lossy();
        if is_git_injection_variable(&key) {
            command.env_remove(key.as_ref());
        }
    }
}

fn is_git_injection_variable(key: &str) -> bool {
    #[cfg(windows)]
    let matches = |candidate: &str| key.eq_ignore_ascii_case(candidate);
    #[cfg(not(windows))]
    let matches = |candidate: &str| key == candidate;

    [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CEILING_DIRECTORIES",
        "GIT_CONFIG_COUNT",
    ]
    .into_iter()
    .any(matches)
        || matches("GIT_CONFIG_KEY_")
        || matches("GIT_CONFIG_VALUE_")
        || {
            #[cfg(windows)]
            {
                key.to_ascii_uppercase().starts_with("GIT_CONFIG_KEY_")
                    || key.to_ascii_uppercase().starts_with("GIT_CONFIG_VALUE_")
            }
            #[cfg(not(windows))]
            {
                key.starts_with("GIT_CONFIG_KEY_") || key.starts_with("GIT_CONFIG_VALUE_")
            }
        }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RunOutcome {
    Completed,
    Failed,
    TimedOut,
    OutputOverflow,
}

enum Stream {
    Stdout,
    Stderr,
}

async fn read_limited<R: tokio::io::AsyncRead + Unpin>(mut reader: R) -> (Vec<u8>, bool) {
    let mut output = Vec::new();
    let mut buf = [0; 4096];
    loop {
        let Ok(read) = reader.read(&mut buf).await else {
            return (output, true);
        };
        if read == 0 {
            return (output, false);
        }
        let remaining = CommandRunner::OUTPUT_LIMIT.saturating_sub(output.len());
        let keep = remaining.min(read);
        output.extend_from_slice(&buf[..keep]);
        if keep != read {
            return (output, true);
        }
    }
}

/// A process identity that resists PID reuse where the operating system exposes
/// a creation timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProcessLease {
    pub pid: u32,
    pub created: u64,
}

/// Whether a process lease is certainly live, dead, replaced, or could not be probed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessLiveness {
    Live,
    Dead,
    Replaced,
    Unknown,
}

/// Capture the current process identity.
///
/// `created` distinguishes this process from a later one that reuses its PID:
/// on Windows the `GetProcessTimes` creation FILETIME; on Linux a digest of the
/// boot id and the process's start time in ticks since boot (see
/// `unix_lease::start`); on macOS the start time `proc_pidinfo` reports. Other
/// platforms deliberately return no lease: a PID alone is not a safe owner
/// identity after reuse.
pub fn current_process_lease() -> Option<ProcessLease> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess,
            GetProcessTimes,
        };

        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let current = unsafe { GetCurrentProcess() };
        // SAFETY: all pointers are valid writable FILETIME values for this call.
        let ok =
            unsafe { GetProcessTimes(current, &mut created, &mut exited, &mut kernel, &mut user) };
        if ok == 0 {
            return None;
        }
        Some(ProcessLease {
            pid: std::process::id(),
            created: u64::from(created.dwLowDateTime) | (u64::from(created.dwHighDateTime) << 32),
        })
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let pid = std::process::id();
        unix_lease::start(pid).ok().map(|start| ProcessLease {
            pid,
            created: start.created,
        })
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// Determine whether `lease` is live without treating probe failures as death.
///
/// Only [`ProcessLiveness::Dead`] and [`ProcessLiveness::Replaced`] authorize
/// recovery. Access, wait, and timestamp probe failures remain [`ProcessLiveness::Unknown`].
pub fn process_lease_liveness(lease: ProcessLease) -> ProcessLiveness {
    if lease.pid == 0 {
        return ProcessLiveness::Unknown;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{
            CloseHandle,
            FILETIME,
            GetLastError,
        };
        use windows_sys::Win32::System::Threading::{
            GetProcessTimes,
            OpenProcess,
            WaitForSingleObject,
        };

        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const SYNCHRONIZE: u32 = 0x0010_0000;
        const ERROR_INVALID_PARAMETER: u32 = 87;
        const WAIT_OBJECT_0: u32 = 0;
        const WAIT_TIMEOUT_MS: u32 = 258;
        // SAFETY: by-value arguments only; the non-null handle is closed below.
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE,
                0,
                lease.pid,
            )
        };
        if handle.is_null() {
            return if unsafe { GetLastError() } == ERROR_INVALID_PARAMETER {
                ProcessLiveness::Dead
            } else {
                ProcessLiveness::Unknown
            };
        }
        // SAFETY: `handle` is valid and the timeout is zero.
        let wait = unsafe { WaitForSingleObject(handle, 0) };
        if wait == WAIT_OBJECT_0 {
            unsafe { CloseHandle(handle) };
            return ProcessLiveness::Dead;
        }
        if wait != WAIT_TIMEOUT_MS {
            unsafe { CloseHandle(handle) };
            return ProcessLiveness::Unknown;
        }
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        // SAFETY: the handle and all out-pointers are valid.
        let ok =
            unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) };
        unsafe { CloseHandle(handle) };
        if ok == 0 {
            return ProcessLiveness::Unknown;
        }
        let created = u64::from(created.dwLowDateTime) | (u64::from(created.dwHighDateTime) << 32);
        if lease.created == created {
            ProcessLiveness::Live
        } else {
            ProcessLiveness::Replaced
        }
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        match unix_lease::start(lease.pid) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => ProcessLiveness::Dead,
            Err(_) => ProcessLiveness::Unknown,
            Ok(start) if start.created != lease.created => ProcessLiveness::Replaced,
            // A zombie has exited: it holds nothing but its exit status.
            Ok(start) if start.exited => ProcessLiveness::Dead,
            Ok(_) => ProcessLiveness::Live,
        }
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = lease;
        ProcessLiveness::Unknown
    }
}

/// Process start identities on the unix platforms that expose one.
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix_lease {
    /// What [`start`] learns about a process.
    pub(super) struct Start {
        /// The lease's `created`: stable for the process's life and different
        /// for any later process reusing the PID.
        pub(super) created: u64,
        /// The process has exited and only its zombie remains.
        pub(super) exited: bool,
    }

    /// The start identity of `pid`; `NotFound` when no such process exists.
    ///
    /// Linux reports the start time in clock ticks since boot (`/proc/<pid>/stat`
    /// field 22), unique only within one boot, so it is combined with the boot
    /// id. `btime` would make it absolute, but it moves when the clock is
    /// stepped, and a live process must never look replaced.
    #[cfg(target_os = "linux")]
    pub(super) fn start(pid: u32) -> std::io::Result<Start> {
        let invalid =
            || std::io::Error::new(std::io::ErrorKind::InvalidData, "malformed /proc stat");
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
        // The command name (field 2) is parenthesised and may itself hold spaces
        // or parentheses, so the fixed fields resume after the last `)`: field 3
        // (state) is the first there, field 22 (starttime) the twentieth.
        let (_, rest) = stat.rsplit_once(')').ok_or_else(invalid)?;
        let fields: Vec<&str> = rest.split_whitespace().collect();
        let state = fields.first().ok_or_else(invalid)?;
        let ticks: u64 = fields
            .get(19)
            .and_then(|field| field.parse().ok())
            .ok_or_else(invalid)?;
        let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        let digest = hrdr_llm::sha256_hex(format!("{}:{ticks}", boot_id.trim()).as_bytes());
        let created = u64::from_str_radix(&digest[..16], 16).map_err(|_| invalid())?;
        Ok(Start {
            created,
            exited: matches!(*state, "Z" | "X"),
        })
    }

    /// macOS reports the start time as wall-clock seconds and microseconds,
    /// fixed when the process starts.
    #[cfg(target_os = "macos")]
    pub(super) fn start(pid: u32) -> std::io::Result<Start> {
        let pid = libc::c_int::try_from(pid)
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::NotFound))?;
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>())
            .map_err(|_| std::io::Error::other("proc_bsdinfo size"))?;
        // SAFETY: `info` is a valid, writable `proc_bsdinfo` of exactly `size`
        // bytes, and `proc_pidinfo` writes at most `size` bytes into it.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                std::ptr::from_mut(&mut info).cast(),
                size,
            )
        };
        if written != size {
            let error = std::io::Error::last_os_error();
            // Only ESRCH means the process is gone. Anything else — EPERM for
            // another user's process above all — is a probe failure, and must
            // never read as death.
            return Err(if error.raw_os_error() == Some(libc::ESRCH) {
                std::io::Error::from(std::io::ErrorKind::NotFound)
            } else {
                error
            });
        }
        Ok(Start {
            created: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
            exited: info.pbi_status == libc::SZOMB,
        })
    }
}

/// True only when `lease` still denotes the same live Windows process.
///
/// Prefer [`process_lease_liveness`] where recovery decisions distinguish an
/// inaccessible process from a confirmed-dead process.
pub fn same_live_process(lease: ProcessLease) -> bool {
    matches!(process_lease_liveness(lease), ProcessLiveness::Live)
}

/// Whether process `pid` is still running.
///
/// For telling an abandoned lock or per-process directory from one a live hrdr
/// still owns, so every answer this cannot give is "alive": waiting out a lock or
/// keeping a stale directory is recoverable, reaping a live process's is not.
/// Verified on Linux locally; the Windows arm is exercised by the cross-process
/// lock tests on the Windows CI runner.
pub fn process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // `kill(0, 0)` would probe this process's own group and `-1` every
        // process; no real pid is either.
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        if pid <= 0 {
            return false;
        }
        // SAFETY: signal 0 delivers nothing; the call only reports existence.
        if unsafe { libc::kill(pid, 0) } == 0 {
            return true;
        }
        // Only ESRCH proves it is gone. EPERM is a live process of another user.
        std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{
            CloseHandle,
            GetLastError,
        };
        use windows_sys::Win32::System::Threading::{
            OpenProcess,
            WaitForSingleObject,
        };

        // Fixed Win32 ABI values, spelled out: the names are what move between
        // `windows-sys` releases.
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const SYNCHRONIZE: u32 = 0x0010_0000;
        const ERROR_INVALID_PARAMETER: u32 = 87;
        const WAIT_OBJECT_0: u32 = 0;

        // SAFETY: by-value arguments only; a non-null handle is closed exactly
        // once, below.
        let handle =
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            // No such pid is the one refusal that means gone; access denied is a
            // live process hrdr may not open.
            return unsafe { GetLastError() } != ERROR_INVALID_PARAMETER;
        }
        // A process handle is signalled once the process has exited — unlike its
        // exit code, which a live process can never be told apart from one that
        // exited with `STILL_ACTIVE`. A failed wait answers "alive".
        let wait = unsafe { WaitForSingleObject(handle, 0) };
        unsafe { CloseHandle(handle) };
        wait != WAIT_OBJECT_0
    }
}

/// Put `cmd`'s future child in a position to have its whole process tree
/// killed later, not just its own pid. Call this before `spawn()`, alongside
/// the stdio/`kill_on_drop` setup every call site already does.
///
/// Unix: makes the child the leader of a brand new process group
/// (`process_group(0)` — pgid becomes the child's own pid), so
/// [`ProcessGroup::kill`] can later signal `-pgid` for the whole group.
///
/// Windows: spawns the child suspended. Grouping needs a process handle to
/// assign into a Job Object, which exists only after spawn, and a child that
/// ran in between could start a process outside the job — so it does not run
/// until [`ProcessGroup::attach`] has assigned it and resumes it. **Every
/// configured spawn must therefore be followed by `attach`**, which resumes the
/// child whether or not the assignment succeeds.
pub(crate) fn configure(cmd: &mut tokio::process::Command) {
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        // `CREATE_SUSPENDED`, a fixed Win32 ABI value spelled out: the names
        // are what move between `windows-sys` releases.
        const CREATE_SUSPENDED: u32 = 0x0000_0004;
        cmd.creation_flags(CREATE_SUSPENDED);
    }
}

/// Spawn `cmd` with its whole process tree made killable: `configure` it,
/// `spawn()` it, and `ProcessGroup::attach` a group to the resulting
/// child — the three steps that only work together, in that order.
///
/// Prefer this over a bare `cmd.spawn()` for anything long-running. The stdio
/// and `kill_on_drop(true)` setup stays with the caller (it differs per site);
/// what this owns is the tree-kill invariant: `kill_on_drop`, and an explicit
/// `child.kill()`, both act only on the single pid tokio spawned — the shell
/// leader — so whatever that shell forked survives them. See the module docs
/// for how each platform makes the tree reachable instead.
///
/// The returned [`GroupKill`] is the one place the explicit tree-kill is
/// written; call [`GroupKill::kill`] on whatever path decides to stop the child
/// early (a timeout elapsing, an output cap overflowing). The
/// dropped-future path needs no call — the guard's `Drop` covers it. A path
/// that completes *normally* must [`release`](GroupKill::release) the guard
/// first: the drop SIGKILLs the whole group, and a descendant the command
/// backgrounded on purpose (stdio redirected away from the caller's pipes)
/// legitimately outlives the leader.
///
/// The spawn is deliberately *outside* the caller's timeout race: the pid and
/// group handle have to be captured while the `Child` is still in hand, and the
/// timed future typically consumes it (`wait_with_output()`).
///
/// A failed attach is fatal: the child is dropped (and so reaped by
/// `kill_on_drop`) and the error propagates, so a caller never runs a child
/// whose tree it cannot kill.
pub fn spawn_group(
    cmd: &mut tokio::process::Command,
) -> io::Result<(tokio::process::Child, GroupKill)> {
    let (child, group) = spawn_attached(cmd)?;
    let pid = child.id();
    let group = group?;
    Ok((
        child,
        GroupKill {
            group: Some(group),
            pid,
        },
    ))
}

/// Like [`spawn_group`], but a failed *attach* is not fatal: the child is
/// returned anyway, with a [`GroupKill`] whose [`kill`](GroupKill::kill) is a
/// no-op. Only a spawn failure is an error.
///
/// For callers whose child is worth running even un-guarded — a formatter hook
/// is useful whether or not its forks can be reached later — where refusing to
/// run it would be the bigger regression. (Attach only ever fails on Windows,
/// where it creates a Job Object.)
pub fn spawn_group_best_effort(
    cmd: &mut tokio::process::Command,
) -> io::Result<(tokio::process::Child, GroupKill)> {
    let (child, group) = spawn_attached(cmd)?;
    let pid = child.id();
    Ok((
        child,
        GroupKill {
            group: group.ok(),
            pid,
        },
    ))
}

/// A spawned child's tree-kill handle: the `ProcessGroup` guard plus the pid
/// `ProcessGroup::kill` needs, captured at spawn so the caller doesn't have to
/// carry it past the point where the `Child` is moved into a timed future.
///
/// `group` is `None` only for a `spawn_group_best_effort` child whose attach
/// failed; [`kill`](GroupKill::kill) is then a no-op and only `kill_on_drop` (or
/// an explicit child kill) reaches the leader.
pub struct GroupKill {
    group: Option<ProcessGroup>,
    pid: Option<u32>,
}

impl GroupKill {
    /// Kill the whole tree, now — the explicit path (timeout, output cap).
    /// Pair with a direct child kill where the leader must also be reaped
    /// immediately rather than whenever the `Child` is dropped.
    pub fn kill(&self) {
        if let Some(group) = &self.group {
            group.kill(self.pid);
        }
    }

    /// Release a normally completed group: from here on both
    /// [`kill`](GroupKill::kill) and the guard's `Drop` are no-ops. A caller
    /// that completed *normally* must call this before the guard drops — a
    /// command can background a child on purpose (stdio redirected away from
    /// the caller's pipes), and the drop's group-kill would kill it the moment
    /// the leader exits.
    ///
    /// The OS resource is closed after making its drop harmless: on windows
    /// the job's kill-on-close limit is cleared first, so closing the handle
    /// neither leaks it nor kills the child at hrdr's exit. If clearing fails,
    /// the group is forgotten instead, leaving the handle open rather than
    /// killing descendants after a success.
    pub fn release(&mut self) {
        if let Some(mut group) = self.group.take()
            && group.release().is_err()
        {
            // Preserving normal-completion semantics is safer than dropping an
            // armed Windows job, which would kill descendants after success.
            std::mem::forget(group);
        }
        self.pid = None;
    }
}

/// Handle to whatever OS resource lets [`kill`](ProcessGroup::kill) take down
/// an entire process tree spawned through a [`configure`]d `Command`.
///
/// Unix carries the leader pid (which *is* the group's pgid) so both an explicit
/// [`kill`](ProcessGroup::kill) and the guard's `Drop` can signal `-pgid`.
/// Windows carries the Job Object the child was assigned to.
pub(crate) struct ProcessGroup {
    #[cfg(unix)]
    pgid: Option<u32>,
    #[cfg(windows)]
    job: std::sync::Arc<windows_job::Job>,
    /// Its entry in [`LIVE_GROUPS`].
    entry: u64,
}

/// Every group that was attached and has been neither killed nor released, for
/// [`end_all_process_groups`].
static LIVE_GROUPS: LiveGroups = LiveGroups::new();

/// Kill every process group hrdr has running, and each one attached from now
/// on: for a process that is about to end without running its guards' `Drop`.
pub fn end_all_process_groups() {
    LIVE_GROUPS.end(|| {});
}

/// [`end_all_process_groups`], running `then` once the listed groups are killed,
/// before the wait for the spawns under way.
pub(crate) fn end_process_groups(then: impl FnOnce()) {
    LIVE_GROUPS.end(then);
}

/// Whether [`end_all_process_groups`] has run.
pub fn process_groups_ended() -> bool {
    LIVE_GROUPS.lock().ended
}

/// What it takes to kill a group without its guard.
struct LiveGroup {
    /// The group, and its leader's pid.
    #[cfg(unix)]
    pgid: u32,
    /// The leader as it was when attached, where the platform tells processes
    /// apart.
    #[cfg(unix)]
    leader: Option<ProcessLease>,
    #[cfg(windows)]
    job: std::sync::Arc<windows_job::Job>,
}

impl LiveGroup {
    fn kill(&self) {
        #[cfg(unix)]
        {
            // A caller may reap the leader before it releases or drops the
            // guard. A pid whose group still has members cannot be given out
            // again, so the group is still the right one; a pid that now names
            // another process means the group is empty, and is left alone.
            if self
                .leader
                .is_some_and(|l| process_lease_liveness(l) == ProcessLiveness::Replaced)
            {
                return;
            }
            unix_group_kill(self.pgid);
        }
        #[cfg(windows)]
        self.job.terminate();
    }
}

struct LiveGroups {
    state: std::sync::Mutex<LiveState>,
    /// Signalled when a spawn under way is over.
    spawned: std::sync::Condvar,
}

struct LiveState {
    ended: bool,
    /// Spawns under way: a child that may not be listed yet.
    spawning: usize,
    next_entry: u64,
    groups: Vec<(u64, LiveGroup)>,
}

impl LiveGroups {
    const fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(LiveState {
                ended: false,
                spawning: 0,
                next_entry: 0,
                groups: Vec::new(),
            }),
            spawned: std::sync::Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LiveState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Hold [`Self::end`] back from returning until the guard drops, or refuse
    /// once ended.
    fn spawning(&self) -> io::Result<Spawning<'_>> {
        let mut state = self.lock();
        if state.ended {
            return Err(io::Error::other("hrdr is ending: nothing more is started"));
        }
        state.spawning += 1;
        Ok(Spawning(self))
    }

    /// List `group`, or kill it at once after [`Self::end`].
    fn add(&self, group: LiveGroup) -> u64 {
        let mut state = self.lock();
        let entry = state.next_entry;
        state.next_entry += 1;
        if state.ended {
            group.kill();
        } else {
            state.groups.push((entry, group));
        }
        entry
    }

    fn remove(&self, entry: u64) {
        self.lock().groups.retain(|(e, _)| *e != entry);
    }

    /// Whether the group `pgid` is listed.
    #[cfg(all(test, unix))]
    fn holds(&self, pgid: u32) -> bool {
        self.lock().groups.iter().any(|(_, g)| g.pgid == pgid)
    }

    fn end(&self, then: impl FnOnce()) {
        let mut state = self.lock();
        state.ended = true;
        for (_, group) in state.groups.drain(..) {
            group.kill();
        }
        then();
        // A child spawned but not yet attached is killed as it is listed. The
        // bound is for a spawn that hangs.
        let _ = self
            .spawned
            .wait_timeout_while(state, SPAWN_SETTLE_TIMEOUT, |state| state.spawning > 0);
    }
}

/// How long ending waits for the spawns under way.
const SPAWN_SETTLE_TIMEOUT: Duration = Duration::from_secs(2);

/// A spawn under way, from [`LiveGroups::spawning`].
struct Spawning<'a>(&'a LiveGroups);

impl Drop for Spawning<'_> {
    fn drop(&mut self) {
        self.0.lock().spawning -= 1;
        self.0.spawned.notify_all();
    }
}

/// [`configure`] `cmd`, spawn it and attach its group, refused once
/// [`end_all_process_groups`] has run and seen through before it returns. The
/// attach's own failure is handed back with the child.
pub(crate) fn spawn_attached(
    cmd: &mut tokio::process::Command,
) -> io::Result<(tokio::process::Child, io::Result<ProcessGroup>)> {
    let _spawning = LIVE_GROUPS.spawning()?;
    configure(cmd);
    let child = cmd.spawn()?;
    let group = ProcessGroup::attach(&child);
    Ok((child, group))
}

/// The identity of the running process `pid`, where the platform has one.
#[cfg(unix)]
fn lease_of(pid: u32) -> Option<ProcessLease> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        unix_lease::start(pid).ok().map(|start| ProcessLease {
            pid,
            created: start.created,
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

impl ProcessGroup {
    /// Attach to `child` right after spawning it (before awaiting anything
    /// else on it). Unix: records the leader pid (the group already exists
    /// because `cmd` was [`configure`]d before `spawn()`). Windows: creates a
    /// kill-on-close Job Object and assigns `child` to it.
    pub(crate) fn attach(child: &tokio::process::Child) -> io::Result<Self> {
        #[cfg(unix)]
        {
            let pgid = child.id();
            let entry = match pgid {
                Some(pgid) => LIVE_GROUPS.add(LiveGroup {
                    pgid,
                    leader: lease_of(pgid),
                }),
                // Already reaped: there is nothing to list, and `u64::MAX`
                // names no entry.
                None => u64::MAX,
            };
            Ok(Self { pgid, entry })
        }
        #[cfg(windows)]
        {
            // The child was spawned suspended (see `configure`), so nothing it
            // starts can escape the job. It must run either way: resume it
            // before reporting a failed assignment.
            let job = windows_job::Job::new_and_assign(child);
            windows_job::resume(child)?;
            let job = std::sync::Arc::new(job?);
            let entry = LIVE_GROUPS.add(LiveGroup {
                job: std::sync::Arc::clone(&job),
            });
            Ok(Self { job, entry })
        }
    }

    /// Kill every process in the tree, now. `pid` is the child's own pid, as
    /// reported by `Child::id()` right after spawn — used on unix to target
    /// `-pid` (the whole process group); ignored on windows, where the job
    /// handle alone identifies the whole tree.
    ///
    /// A `pid` of `None` (the child already reaped) is a silent no-op. The
    /// guard's `Drop` performs the same group-kill, so the explicit call here
    /// is really just "don't wait for the drop" on the timeout/overflow paths.
    pub(crate) fn kill(&self, pid: Option<u32>) {
        #[cfg(unix)]
        {
            if let Some(pid) = pid {
                unix_group_kill(pid);
                LIVE_GROUPS.remove(self.entry);
            }
        }
        #[cfg(windows)]
        {
            let _ = pid;
            self.job.terminate();
            LIVE_GROUPS.remove(self.entry);
        }
    }

    /// Make normal completion harmless before this guard closes its OS resource.
    /// CommandRunner calls this only after reaping the leader and observing EOF on
    /// both captured streams.
    pub(crate) fn release(&mut self) -> io::Result<()> {
        LIVE_GROUPS.remove(self.entry);
        #[cfg(unix)]
        {
            self.pgid = None;
            Ok(())
        }
        #[cfg(windows)]
        {
            self.job.release()
        }
    }
}

#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        // The drop-path backstop: a cancelled turn `abort()`s its task, which
        // drops this guard's locals without calling `kill()`. `kill_on_drop`
        // only reaps the leader; this takes the whole group down, so "Esc stops
        // everything" holds on unix too (matching the Windows job-handle-close
        // behaviour).
        //
        // NOT harmless on the normal path: a descendant that outlives the
        // leader (a child the command backgrounded with stdio redirected away
        // from the caller's pipes) is still in the group and is SIGKILLed
        // here. A caller that completed normally MUST call
        // [`GroupKill::release`] before dropping the guard so such a child
        // survives; this drop is the cancellation backstop, for the paths
        // where the task was torn down without an explicit `kill()`.
        if let Some(pgid) = self.pgid {
            unix_group_kill(pgid);
        }
        LIVE_GROUPS.remove(self.entry);
    }
}

#[cfg(windows)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        // Before the job's handle goes: closing its last one is the kill.
        LIVE_GROUPS.remove(self.entry);
    }
}

/// SIGKILL the whole process group led by `pid` (`kill(-pid)`).
///
/// Guards `pid > 1`: `-0` would signal the *caller's* own group and `-1` every
/// process on the system. A real child pid from `Child::id()` is always `> 1`,
/// so this only ever hardens against future misuse. ESRCH (group already gone)
/// is the common, ignored case.
#[cfg(unix)]
fn unix_group_kill(pid: u32) {
    if pid > 1 {
        // SAFETY: `libc::kill` is a plain syscall wrapper; with any argument it
        // can only fail (ESRCH/EPERM), never cause undefined behaviour.
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
}

#[cfg(windows)]
mod windows_job {
    use std::io;

    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject,
        CreateJobObjectW,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation,
        SetInformationJobObject,
        TerminateJobObject,
    };

    /// A Windows Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` set:
    /// every process assigned to it — and anything *that* spawns, unless it
    /// opts out with `CREATE_BREAKAWAY_FROM_JOB` — is terminated the moment
    /// the job is explicitly terminated or its last handle is closed. This is
    /// the Windows analogue of a unix process group plus `kill(-pgid)`.
    pub(crate) struct Job {
        handle: windows_sys::Win32::Foundation::HANDLE,
    }

    // The HANDLE is an opaque kernel-object reference; nothing about it is
    // thread-affine, so it's fine to hold across await points / move between
    // the tokio runtime's worker threads.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    /// Resume `child`, spawned suspended by [`super::configure`]: every thread
    /// it has — a process created suspended has only its main thread, which
    /// `std` does not hand back. A child that cannot be resumed is terminated,
    /// never left frozen.
    pub(crate) fn resume(child: &tokio::process::Child) -> io::Result<()> {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot,
            TH32CS_SNAPTHREAD,
            THREADENTRY32,
            Thread32First,
            Thread32Next,
        };
        use windows_sys::Win32::System::Threading::{
            OpenThread,
            ResumeThread,
            THREAD_SUSPEND_RESUME,
            TerminateProcess,
        };

        let Some(pid) = child.id() else {
            return Ok(()); // already exited: nothing left to resume
        };
        let resumed = (|| {
            // SAFETY: a snapshot handle, checked against INVALID_HANDLE_VALUE and
            // closed below; `entry` is sized as the API requires before use.
            let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
            if snapshot == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
            entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
            let mut found = 0;
            let mut more = unsafe { Thread32First(snapshot, &mut entry) } != 0;
            let mut outcome = Ok(());
            while more {
                if entry.th32OwnerProcessID == pid {
                    found += 1;
                    // SAFETY: a thread id from the snapshot; the handle is
                    // checked and closed.
                    let thread =
                        unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
                    if thread.is_null() || unsafe { ResumeThread(thread) } == u32::MAX {
                        outcome = Err(io::Error::last_os_error());
                    }
                    if !thread.is_null() {
                        unsafe { CloseHandle(thread) };
                    }
                }
                more = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
            }
            unsafe { CloseHandle(snapshot) };
            if found == 0 && outcome.is_ok() {
                outcome = Err(io::Error::other(
                    "the suspended child has no thread to resume",
                ));
            }
            outcome
        })();
        if resumed.is_err()
            && let Some(raw) = child.raw_handle()
        {
            // SAFETY: the child's own process handle, valid while `child` lives.
            unsafe { TerminateProcess(raw, 1) };
        }
        resumed
    }

    impl Job {
        #[cfg(test)]
        pub(crate) fn raw_handle(&self) -> windows_sys::Win32::Foundation::HANDLE {
            self.handle
        }

        /// Create a fresh kill-on-close job and assign `child` to it.
        pub(crate) fn new_and_assign(child: &tokio::process::Child) -> io::Result<Self> {
            // SAFETY: FFI calls per the documented Win32 Job Object API,
            // using out-parameters/handles exactly as their signatures
            // require; every failure path is checked and propagated.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Self { handle };

            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = unsafe {
                SetInformationJobObject(
                    job.handle,
                    JobObjectExtendedLimitInformation,
                    std::ptr::addr_of!(info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error()); // `job`'s Drop closes the handle
            }

            let Some(raw) = child.raw_handle() else {
                return Err(io::Error::other("child has already exited"));
            };
            let ok = unsafe { AssignProcessToJobObject(job.handle, raw) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }

        /// Terminate everything in the job immediately.
        pub(crate) fn terminate(&self) {
            // SAFETY: `handle` is a valid Job Object handle for the lifetime
            // of `self`.
            unsafe {
                TerminateJobObject(self.handle, 1);
            }
        }

        /// Clear `KILL_ON_JOB_CLOSE` so normal completion can close this handle
        /// without terminating descendants that deliberately outlive the leader.
        pub(crate) fn release(&self) -> io::Result<()> {
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: `handle` is valid and `info` is the documented structure
            // for this information class. A failure leaves kill-on-close armed;
            // the caller then forgets the group, leaving the handle open.
            let ok = unsafe {
                SetInformationJobObject(
                    self.handle,
                    JobObjectExtendedLimitInformation,
                    std::ptr::addr_of_mut!(info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // Closing the job's last handle terminates anything still in it
            // (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) — the drop-path backstop,
            // mirroring what `kill_on_drop` gives the leader pid on unix, but
            // covering the whole tree.
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::path::Path;
    #[cfg(target_os = "linux")]
    use std::path::PathBuf;
    use std::time::Instant;

    use super::resolve_deleted_exe;
    use crate::test_env;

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
        use std::os::unix::ffi::{
            OsStrExt,
            OsStringExt,
        };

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
        use std::os::unix::ffi::{
            OsStrExt,
            OsStringExt,
        };

        let dir = tempfile::tempdir().expect("temp dir");
        let real = dir.path().join(OsString::from_vec(b"h\xFFrdr".to_vec()));
        touch(&real);
        let mut deleted = OsString::from_vec(real.as_os_str().as_bytes().to_vec());
        deleted.push(" (deleted)");
        let deleted = PathBuf::from(deleted);

        assert_eq!(resolve_deleted_exe(deleted), real);
    }

    /// A grandchild started by a `configure`d command is reachable through
    /// its group: the kill reaches it, not just the leader.
    ///
    /// This exercises the primitive directly (spawn a shell that backgrounds
    /// a sleep, then kill the group) rather than going through a `Tool`, to
    /// keep the unit test fast and independent of any particular call site's
    /// plumbing. The end-to-end version (via the `shell` tool's timeout path)
    /// lives in `tools/shell/tests.rs`
    /// (`timeout_kills_the_whole_process_tree_not_just_the_leader`).
    /// On Windows a configured child does not run until `attach` has put it in
    /// its job: it is spawned suspended, so nothing it starts can be created
    /// before the job exists to hold it. Once attached it runs normally.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_configured_child_waits_for_attach_on_windows() {
        let mut cmd = tokio::process::Command::new("cmd.exe");
        cmd.args(["/C", "exit 0"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        super::configure(&mut cmd);
        let mut child = cmd.spawn().unwrap();

        // Ample time for `cmd /C exit 0` to finish — had it been running.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(
            child.try_wait().unwrap().is_none(),
            "a configured child must not run before it is attached"
        );

        let _group = super::ProcessGroup::attach(&child).unwrap();
        let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
            .await
            .expect("an attached child runs to completion")
            .unwrap();
        assert!(status.success());
    }

    #[tokio::test]
    async fn killing_the_group_reaches_a_backgrounded_grandchild() {
        let Some(shell) = test_env::shell() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let grandchild = test_env::Grandchild::new(dir.path());

        let mut cmd = shell.command(&grandchild.under_a_busy_leader(shell));
        cmd.stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        super::configure(&mut cmd);

        let mut child = cmd.spawn().unwrap();
        let pid = child.id();
        let group = super::ProcessGroup::attach(&child).unwrap();

        grandchild.wait_running().await;
        group.kill(pid);
        let _ = child.kill().await; // reap the leader, as every real call site does

        assert!(
            !grandchild.is_alive().await,
            "the grandchild is still running — the group kill never reached it"
        );
    }

    /// The Esc/cancel path drops the future's locals without calling `kill()`.
    /// Dropping the [`ProcessGroup`](super::ProcessGroup) guard must still take
    /// the whole tree down, not just the leader `kill_on_drop` reaps.
    #[tokio::test]
    async fn dropping_the_guard_kills_the_group_not_just_the_leader() {
        let Some(shell) = test_env::shell() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let grandchild = test_env::Grandchild::new(dir.path());

        let mut cmd = shell.command(&grandchild.under_a_busy_leader(shell));
        cmd.stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        super::configure(&mut cmd);

        let child = cmd.spawn().unwrap();
        let group = super::ProcessGroup::attach(&child).unwrap();
        grandchild.wait_running().await;

        // Simulate the cancelled future's teardown: drop the guard (group-kill
        // via `Drop`) and the child (`kill_on_drop` reaps the leader). No
        // explicit `kill()` call — that is the whole point.
        drop(group);
        drop(child);

        assert!(
            !grandchild.is_alive().await,
            "the grandchild is still running — dropping the guard did not reach it"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn releasing_a_completed_group_closes_its_job_handle() {
        use windows_sys::Win32::Foundation::GetHandleInformation;

        let mut command = tokio::process::Command::new("cmd");
        // Not `timeout`: it refuses redirected stdin and exits at once, so the
        // "running" child this test needs was already gone.
        command
            .args(["/c", "ping -n 60 127.0.0.1 >nul"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        super::configure(&mut command);
        let mut child = command.spawn().unwrap();
        let mut group = super::ProcessGroup::attach(&child).unwrap();
        let handle = group.job.raw_handle();

        group.release().unwrap();
        drop(group);
        let mut flags = 0;
        // SAFETY: `handle` was a Job Object handle and is only passed back to
        // Win32 to confirm Drop closed it.
        assert_eq!(unsafe { GetHandleInformation(handle, &mut flags) }, 0);
        assert!(
            child.try_wait().unwrap().is_none(),
            "release must not kill the child"
        );
        child.kill().await.unwrap();
        child.wait().await.unwrap();
    }

    /// The limit for a runner test about anything but the limit: a loaded machine
    /// can take longer than the shipped one just to start the program.
    const SLOW_START_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

    #[tokio::test]
    async fn git_runner_uses_a_direct_program_path_and_bounds_output() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let program = dir.path().join("fake-git.cmd");
        #[cfg(not(windows))]
        let program = dir.path().join("fake-git");
        #[cfg(windows)]
        std::fs::write(
            &program,
            "@echo 0123456789012345678901234567890123456789\r\n",
        )
        .unwrap();
        #[cfg(not(windows))]
        {
            hrdr_test_support::write_script(
                &program,
                "#!/bin/sh\nprintf '0123456789012345678901234567890123456789\\n'\n",
            );
        }

        let result = super::CommandRunner::with_timeout(&program, SLOW_START_TIMEOUT)
            .run(dir.path(), &[])
            .await;
        assert_eq!(result.kind, super::CommandRunKind::Completed);
        assert_eq!(result.status, Some(0));
        assert_eq!(
            std::str::from_utf8(&result.stdout).unwrap().trim(),
            "0123456789012345678901234567890123456789"
        );
        assert!(result.stderr.is_empty());
    }

    /// How long a `CommandRunner` wall-clock test lets the whole run take. Under
    /// a loaded parallel suite on Windows, a `.cmd` printing its output or a
    /// process-tree kill can take seconds, so the budget is generous; what keeps
    /// the tests honest is that it stays far below [`CHILD_WAIT_SECS`], so a
    /// runner that waited for the child instead of stopping early still fails.
    const RUN_BUDGET: std::time::Duration = std::time::Duration::from_secs(20);

    /// How long the wall-clock tests' children would run if nothing stopped
    /// them.
    const CHILD_WAIT_SECS: u64 = 60;

    const _: () = assert!(RUN_BUDGET.as_secs() * 2 <= CHILD_WAIT_SECS);

    #[tokio::test]
    async fn git_runner_kills_an_overflowing_program_without_waiting_for_its_timeout() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let program = dir.path().join("overflowing-git.cmd");
        #[cfg(not(windows))]
        let program = dir.path().join("overflowing-git");
        #[cfg(windows)]
        std::fs::write(
            &program,
            format!(
                "@for /L %%i in (1,1,10000) do @echo 0123456789\r\n@ping -n {} 127.0.0.1 >nul\r\n",
                CHILD_WAIT_SECS + 1
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            let pid = dir.path().join("pid");
            hrdr_test_support::write_script(
                &program,
                &format!(
                    "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\nyes x | head -c {}\nsleep {CHILD_WAIT_SECS}\n",
                    pid.display(),
                    super::CommandRunner::OUTPUT_LIMIT + 1
                ),
            );
        }

        let started = Instant::now();
        let result = tokio::time::timeout(
            RUN_BUDGET,
            super::CommandRunner::with_timeout(
                &program,
                std::time::Duration::from_secs(CHILD_WAIT_SECS),
            )
            .run(dir.path(), &[]),
        )
        .await
        .expect("output overflow must not wait for the child's own timeout");
        assert_eq!(result.kind, super::CommandRunKind::OutputOverflow);
        assert!(started.elapsed() < RUN_BUDGET);
        assert!(result.stdout.len() <= super::CommandRunner::OUTPUT_LIMIT);
        assert!(result.stderr.len() <= super::CommandRunner::OUTPUT_LIMIT);
        #[cfg(unix)]
        {
            let pid = std::fs::read_to_string(dir.path().join("pid"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert!(!super::process_alive(pid), "overflowing child was reaped");
        }
    }

    #[tokio::test]
    async fn normal_runner_preserves_github_environment() {
        static ENVIRONMENT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _environment = ENVIRONMENT.lock().await;
        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let program = dir.path().join("environment-gh.cmd");
        #[cfg(not(windows))]
        let program = dir.path().join("environment-gh");
        #[cfg(windows)]
        std::fs::write(
            &program,
            "@if not \"%GH_TOKEN%\"==\"hrdr-test-token\" exit /b 1\r\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            hrdr_test_support::write_script(
                &program,
                "#!/bin/sh\ntest \"$GH_TOKEN\" = hrdr-test-token\n",
            );
        }
        let old = std::env::var_os("GH_TOKEN");
        // SAFETY: the test serializes and restores this process-wide variable.
        unsafe { std::env::set_var("GH_TOKEN", "hrdr-test-token") };
        let result = super::CommandRunner::with_timeout(&program, SLOW_START_TIMEOUT)
            .run(dir.path(), &[])
            .await;
        // SAFETY: restores the process environment changed above.
        unsafe {
            if let Some(value) = old {
                std::env::set_var("GH_TOKEN", value)
            } else {
                std::env::remove_var("GH_TOKEN")
            }
        };
        assert_eq!(result.kind, super::CommandRunKind::Completed);
        assert_eq!(result.status, Some(0));
    }

    /// A bare program name that is not valid UTF-8 cannot be looked up on
    /// `PATH`; it must be treated as not found rather than handed to
    /// `Command::new` for the OS to search `PATH` again.
    #[cfg(any(unix, windows))]
    #[test]
    fn a_non_utf8_bare_program_name_is_not_found() {
        let name = non_utf8_os_string("hrdr-probe");
        let runner = super::CommandRunner::new(&name);
        assert!(
            runner.program.is_none(),
            "a non-UTF-8 bare name is not found"
        );
    }

    /// A non-UTF-8 `OsString` for a test program name: raw bytes with an
    /// invalid UTF-8 byte on Unix, an unpaired surrogate on Windows.
    #[cfg(unix)]
    fn non_utf8_os_string(prefix: &str) -> std::ffi::OsString {
        use std::os::unix::ffi::OsStrExt;
        let mut bytes = prefix.as_bytes().to_vec();
        bytes.push(0xff);
        std::ffi::OsStr::from_bytes(&bytes).to_os_string()
    }

    #[cfg(windows)]
    fn non_utf8_os_string(prefix: &str) -> std::ffi::OsString {
        use std::os::windows::ffi::OsStringExt;
        let mut units: Vec<u16> = prefix.encode_utf16().collect();
        units.push(0xD800);
        std::ffi::OsString::from_wide(&units)
    }

    /// A bare name resolves to the file a `PATH` search finds — on Windows that
    /// includes a `.cmd` shim, which `Command::new` alone never finds. The search
    /// uses the `PATH` it is given, so a child whose `PATH` is overridden is
    /// resolved against that one.
    #[test]
    fn a_bare_name_resolves_through_the_given_path() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let file = dir.path().join("hrdr-probe-tool.cmd");
        #[cfg(not(windows))]
        let file = dir.path().join("hrdr-probe-tool");
        std::fs::write(&file, "exit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let resolved = super::find_program("hrdr-probe-tool", Some(dir.path().as_os_str()))
            .expect("the tool is found on the given PATH");
        assert_eq!(std::path::Path::new(&resolved), file);
    }

    /// What no search can place is `None`, so a spawn site cannot hand a bare
    /// name to the OS to search again; a path is the spawn's to interpret.
    #[test]
    fn an_unknown_name_is_none_and_a_path_passes_through() {
        let empty = tempfile::tempdir().unwrap();
        let path = Some(empty.path().as_os_str());
        assert_eq!(super::find_program("hrdr-no-such-tool", path), None);
        assert_eq!(
            super::find_program("./bin/tool", path),
            Some(OsStr::new("./bin/tool").to_os_string())
        );
    }

    /// Relative and empty `PATH` entries are dropped before the search: they
    /// resolve against the open folder.
    #[test]
    fn absolute_path_drops_relative_and_empty_entries() {
        let cwd = std::env::current_dir().unwrap();
        let joined = std::env::join_paths([
            std::path::Path::new("."),
            std::path::Path::new(""),
            std::path::Path::new("node_modules/.bin"),
            cwd.as_path(),
        ])
        .unwrap();
        let filtered = super::absolute_path(&joined).expect("one absolute entry remains");
        let entries: Vec<_> = std::env::split_paths(&filtered).collect();
        assert_eq!(entries, vec![cwd]);
        assert!(
            super::absolute_path(OsStr::new(".:node_modules/.bin")).is_none(),
            "no absolute entry remains"
        );
        assert!(super::absolute_path(OsStr::new("")).is_none());
    }

    /// A leading `~` is expanded to the home directory before the absolute-only
    /// filter, so a `~/bin` entry is still searched.
    #[test]
    fn a_tilde_path_entry_expands_to_the_home_directory() {
        let home = crate::sandbox::home_dir().expect("the test sandbox sets a home");
        let joined = std::env::join_paths([std::path::Path::new("~/bin")]).unwrap();
        let filtered =
            super::absolute_path(&joined).expect("the entry expands to an absolute path");
        let entries: Vec<_> = std::env::split_paths(&filtered).collect();
        assert_eq!(entries, vec![home.join("bin")]);

        let dir = tempfile::tempdir_in(&home).unwrap();
        #[cfg(windows)]
        let file = dir.path().join("hrdr-tilde-tool.cmd");
        #[cfg(not(windows))]
        let file = dir.path().join("hrdr-tilde-tool");
        std::fs::write(&file, "exit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let tilde_entry = format!("~/{}", dir.path().file_name().unwrap().to_string_lossy());
        let found = super::find_program("hrdr-tilde-tool", Some(OsStr::new(&tilde_entry)))
            .expect("the tool is found through its ~/ PATH entry");
        assert_eq!(std::path::Path::new(&found), file);
    }

    /// With `PATH` unset on Unix a bare name is still found in the fixed system
    /// directories, so the system shell stays available.
    #[cfg(unix)]
    #[test]
    fn an_unset_path_searches_the_fixed_system_directories() {
        let expected: Vec<_> = super::UNIX_SYSTEM_SEARCH_DIRS
            .iter()
            .map(std::path::PathBuf::from)
            .collect();
        assert_eq!(
            super::windows_search_dirs(None),
            Vec::<std::path::PathBuf>::new()
        );
        let search = super::default_system_search_path().expect("Unix has system directories");
        let entries: Vec<_> = std::env::split_paths(&search).collect();
        assert_eq!(entries, expected);
        let sh = super::find_in_search("sh", None).expect("sh is in a system directory");
        assert!(std::path::Path::new(&sh).is_absolute(), "{:?}", sh);
        assert!(
            super::find_in_search("hrdr-no-such-tool", None).is_none(),
            "an unknown name is still not found"
        );
    }

    /// A temp dir under the target directory — the same drive as the checkout
    /// and the test's working directory on Windows CI — so a relative path
    /// from the working directory to it always exists.
    fn tempdir_under_target() -> tempfile::TempDir {
        let exe = std::env::current_exe().expect("the test binary path");
        let profile_dir = exe
            .parent()
            .and_then(std::path::Path::parent)
            .expect("the test binary lives under a target profile directory");
        tempfile::tempdir_in(profile_dir).expect("a temp dir under the target directory")
    }

    /// A program found only through a relative `PATH` entry is not found, and
    /// `find_program` returns `None` so a spawn cannot let the OS search that
    /// relative entry itself. The same program through its absolute directory
    /// is found, so the assertion tests the filter and not a missing fixture.
    #[test]
    fn a_relative_path_entry_is_not_searched() {
        let base = tempdir_under_target();
        let cwd = std::env::current_dir().unwrap();
        let relative = hrdr_test_support::relative_path(&cwd, base.path())
            .expect("the fixture shares the working directory's drive");
        #[cfg(windows)]
        let file = base.path().join("hrdr-rel-probe.cmd");
        #[cfg(not(windows))]
        let file = base.path().join("hrdr-rel-probe");
        std::fs::write(&file, "exit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(
            super::find_program("hrdr-rel-probe", Some(relative.as_os_str())),
            None,
            "a relative entry is not a hit"
        );
        let found = super::find_program("hrdr-rel-probe", Some(base.path().as_os_str()))
            .expect("the absolute entry finds it");
        assert_eq!(std::path::Path::new(&found), file);
    }

    /// Writes a fake tool into `dir` under the name the host's lookup finds,
    /// executable on Unix.
    fn write_probe_tool(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
        #[cfg(windows)]
        let file = dir.join(format!("{name}.cmd"));
        #[cfg(not(windows))]
        let file = dir.join(name);
        write_executable(&file);
        file
    }

    /// Writes `file` as a script, executable on Unix.
    fn write_executable(file: &std::path::Path) {
        std::fs::write(file, "exit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    /// Windows with a `PATH` override searches the inherited `PATH` after the
    /// system directories, as std does for a bare name.
    #[test]
    fn windows_override_searches_the_inherited_path_after_system_directories() {
        let temp = tempfile::tempdir().unwrap();
        let override_dir = temp.path().join("override");
        let inherited_dir = temp.path().join("inherited");
        let system_root = temp.path().join("root");
        let system32 = system_root.join("System32");
        std::fs::create_dir_all(&override_dir).unwrap();
        std::fs::create_dir_all(&inherited_dir).unwrap();
        std::fs::create_dir_all(&system32).unwrap();

        let inherited_tool = write_probe_tool(&inherited_dir, "hrdr-inherited-probe");
        assert_eq!(
            super::windows_find_program(
                "hrdr-inherited-probe",
                Some(override_dir.as_os_str()),
                Some(inherited_dir.as_os_str()),
                Some(system_root.as_os_str()),
            )
            .map(std::path::PathBuf::from),
            Some(inherited_tool),
            "a tool only the inherited PATH provides is found"
        );

        let system_tool = write_probe_tool(&system32, "hrdr-inherited-probe");
        assert_eq!(
            super::windows_find_program(
                "hrdr-inherited-probe",
                Some(override_dir.as_os_str()),
                Some(inherited_dir.as_os_str()),
                Some(system_root.as_os_str()),
            )
            .map(std::path::PathBuf::from),
            Some(system_tool),
            "the system directory is searched before the inherited PATH"
        );
    }

    /// The override wins over the inherited `PATH`.
    #[test]
    fn windows_override_wins_over_the_inherited_path() {
        let temp = tempfile::tempdir().unwrap();
        let override_dir = temp.path().join("override");
        let inherited_dir = temp.path().join("inherited");
        std::fs::create_dir_all(&override_dir).unwrap();
        std::fs::create_dir_all(&inherited_dir).unwrap();
        let override_tool = write_probe_tool(&override_dir, "hrdr-override-probe");
        let _inherited_tool = write_probe_tool(&inherited_dir, "hrdr-override-probe");
        assert_eq!(
            super::windows_find_program(
                "hrdr-override-probe",
                Some(override_dir.as_os_str()),
                Some(inherited_dir.as_os_str()),
                None,
            )
            .map(std::path::PathBuf::from),
            Some(override_tool)
        );
    }

    /// A relative entry in the inherited `PATH` is dropped just as in the
    /// primary search.
    #[test]
    fn windows_relative_inherited_path_entry_is_not_searched() {
        let base = tempdir_under_target();
        let cwd = std::env::current_dir().unwrap();
        let relative = hrdr_test_support::relative_path(&cwd, base.path())
            .expect("the fixture shares the working directory's drive");
        let override_dir = tempfile::tempdir().unwrap();
        let _tool = write_probe_tool(base.path(), "hrdr-relative-inherited-probe");
        assert_eq!(
            super::windows_find_program(
                "hrdr-relative-inherited-probe",
                Some(override_dir.path().as_os_str()),
                Some(relative.as_os_str()),
                None,
            ),
            None,
            "a relative inherited entry is not a hit"
        );
        let found = super::windows_find_program(
            "hrdr-relative-inherited-probe",
            Some(override_dir.path().as_os_str()),
            Some(base.path().as_os_str()),
            None,
        )
        .expect("the absolute inherited entry finds it");
        assert_eq!(
            std::path::Path::new(&found),
            write_probe_tool(base.path(), "hrdr-relative-inherited-probe")
        );
    }

    /// A bare name finds a file with a `.exe` extension on the path. On
    /// Windows `PATHEXT` satisfies this lookup; the `.exe` retry rule itself is
    /// covered by `an_extensionless_name_is_also_tried_as_exe`.
    #[test]
    fn windows_lookup_tries_exe_when_the_name_has_no_extension() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hrdr-exe-probe.exe");
        write_executable(&file);
        assert_eq!(
            super::windows_find_program(
                "hrdr-exe-probe",
                Some(dir.path().as_os_str()),
                None,
                None,
            )
            .map(std::path::PathBuf::from),
            Some(file)
        );
    }

    /// An extensionless name is also tried as `<name>.exe`; a name that already
    /// has an extension is not.
    #[test]
    fn an_extensionless_name_is_also_tried_as_exe() {
        assert_eq!(
            super::exe_extension_fallback("hrdr-exe-probe"),
            Some("hrdr-exe-probe.exe".to_string())
        );
        assert_eq!(super::exe_extension_fallback("hrdr-probe.exe"), None);
        assert_eq!(super::exe_extension_fallback("hrdr-probe.cmd"), None);
    }

    /// The path-limited lookup searches only the absolute entries of the path
    /// it is given: a relative entry is dropped, and on Windows neither the
    /// system directories nor the inherited `PATH` supply the name.
    #[test]
    fn find_program_in_path_searches_only_the_given_absolute_entries() {
        let dir = tempdir_under_target();
        let tool = write_probe_tool(dir.path(), "hrdr-path-probe");
        let found = super::find_program_in_path("hrdr-path-probe", dir.path().as_os_str())
            .expect("the absolute entry finds it");
        assert_eq!(std::path::Path::new(&found), tool);

        assert_eq!(
            super::find_program_in_path(&tool.to_string_lossy(), dir.path().as_os_str()),
            None,
            "a value with a separator is not looked up"
        );

        let other = tempfile::tempdir().unwrap();
        assert_eq!(
            super::find_program_in_path("hrdr-path-probe", other.path().as_os_str()),
            None
        );
        let cwd = std::env::current_dir().unwrap();
        let relative = hrdr_test_support::relative_path(&cwd, dir.path())
            .expect("the fixture shares the working directory's drive");
        assert_eq!(
            super::find_program_in_path("hrdr-path-probe", relative.as_os_str()),
            None,
            "a relative entry is not a hit"
        );

        #[cfg(windows)]
        {
            let empty = tempfile::tempdir().unwrap();
            assert_eq!(
                super::find_program_in_path("cmd", empty.path().as_os_str()),
                None,
                "the system directories and inherited PATH are not searched"
            );
        }
    }

    /// A configured command with a separator that is relative is made absolute
    /// against the directory it will run in — so a spawn and an availability
    /// check agree on every OS; Windows resolves a relative `Command::new`
    /// program against hrdr's own working directory, not the child's. An
    /// absolute path and a bare name pass through.
    #[test]
    fn a_relative_program_path_is_absolute_against_its_directory() {
        let root = tempfile::tempdir().unwrap();
        let relative = format!("bin{}server", std::path::MAIN_SEPARATOR);
        let resolved = super::program_path(&relative, root.path());
        assert!(resolved.is_absolute(), "{resolved:?}");
        assert_eq!(resolved, root.path().join(&relative));
        let absolute = root.path().join("server");
        assert_eq!(
            super::program_path(&absolute.to_string_lossy(), root.path()),
            absolute
        );
        assert_eq!(
            super::program_path("server", root.path()),
            std::path::PathBuf::from("server"),
            "a bare name is left for find_program"
        );
    }

    /// The Windows fallback looks in the system directory and then the Windows
    /// directory under an absolute `SystemRoot`, and nowhere for a missing,
    /// empty, or relative `SystemRoot` — never the current directory.
    #[test]
    fn windows_fallback_looks_in_the_system_directories_only() {
        let root = tempfile::tempdir().unwrap();
        let system32 = root.path().join("System32");
        std::fs::create_dir_all(&system32).unwrap();
        let write = |dir: &std::path::Path, name: &str| {
            #[cfg(windows)]
            let file = dir.join(format!("{name}.cmd"));
            #[cfg(not(windows))]
            let file = dir.join(name);
            std::fs::write(&file, "exit 0\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            file
        };
        let system_tool = write(&system32, "hrdr-sys-tool");
        let windows_tool = write(root.path(), "hrdr-win-tool");

        assert_eq!(
            super::windows_fallback_lookup("hrdr-sys-tool", Some(root.path().as_os_str()))
                .map(std::path::PathBuf::from),
            Some(system_tool)
        );
        assert_eq!(
            super::windows_fallback_lookup("hrdr-win-tool", Some(root.path().as_os_str()))
                .map(std::path::PathBuf::from),
            Some(windows_tool)
        );
        assert_eq!(
            super::windows_fallback_lookup("hrdr-missing-tool", Some(root.path().as_os_str())),
            None
        );
        assert_eq!(
            super::windows_fallback_lookup(
                "hrdr-sys-tool",
                Some(std::path::Path::new("relative-system-root").as_os_str())
            ),
            None,
            "a relative SystemRoot is refused"
        );
        assert_eq!(super::windows_fallback_lookup("hrdr-sys-tool", None), None);
        assert_eq!(
            super::windows_search_dirs(Some(OsStr::new(""))),
            Vec::<std::path::PathBuf>::new()
        );
    }

    #[test]
    fn process_lease_probe_is_conservative_when_unavailable() {
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        {
            let lease = super::ProcessLease { pid: 1, created: 1 };
            assert_eq!(super::current_process_lease(), None);
            assert_eq!(
                super::process_lease_liveness(lease),
                super::ProcessLiveness::Unknown
            );
        }
    }

    /// Where the platform has a lease, this process's own reads as live, the
    /// same PID with another start reads as replaced, and an exited, reaped
    /// child reads as dead. Verified locally on Windows; Linux and macOS run on
    /// CI.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_lease_tells_live_replaced_and_dead_apart() {
        let current = super::current_process_lease().expect("this platform has leases");
        assert_eq!(current.pid, std::process::id());
        assert_eq!(super::current_process_lease(), Some(current), "stable");
        assert_eq!(
            super::process_lease_liveness(current),
            super::ProcessLiveness::Live
        );
        let other_start = super::ProcessLease {
            created: current.created ^ 1,
            ..current
        };
        assert_eq!(
            super::process_lease_liveness(other_start),
            super::ProcessLiveness::Replaced
        );

        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--list", "--exact", "no-such-test"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        // Reaped: the PID now names no process, unless the system has already
        // handed it to another one — which must read as replaced, never live.
        let liveness = super::process_lease_liveness(super::ProcessLease { pid, created: 1 });
        assert!(
            matches!(
                liveness,
                super::ProcessLiveness::Dead | super::ProcessLiveness::Replaced
            ),
            "{liveness:?}"
        );
    }

    /// A running process reads as alive, and one that has exited and been reaped
    /// reads as gone — on the platform's own probe, whichever that is.
    #[test]
    fn a_live_process_is_alive_and_a_reaped_one_is_not() {
        assert!(super::process_alive(std::process::id()), "this process");

        let exe = std::env::current_exe().unwrap();
        // `--list` makes the test harness print its test names and exit, so the
        // child runs nothing.
        let mut child = std::process::Command::new(exe)
            .args(["--list", "--exact", "no-such-test"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(
            !super::process_alive(pid),
            "pid {pid} exited and was reaped"
        );
    }
}

#[cfg(all(test, unix))]
mod live_group_tests {
    use super::*;

    /// A child in a group of its own, and that group.
    fn grouped() -> (tokio::process::Child, ProcessGroup, u32) {
        let mut cmd = Command::new("sleep");
        cmd.arg("60").kill_on_drop(true);
        configure(&mut cmd);
        let child = cmd.spawn().expect("sleep starts");
        let group = ProcessGroup::attach(&child).expect("attach");
        let pid = child.id().expect("running");
        (child, group, pid)
    }

    #[tokio::test]
    async fn a_group_is_listed_until_it_is_killed_released_or_dropped() {
        let (_child, group, pid) = grouped();
        assert!(LIVE_GROUPS.holds(pid));
        group.kill(Some(pid));
        assert!(!LIVE_GROUPS.holds(pid), "killed");

        let (_child, mut group, pid) = grouped();
        group.release().expect("release");
        assert!(!LIVE_GROUPS.holds(pid), "released");

        let (_child, group, pid) = grouped();
        drop(group);
        assert!(!LIVE_GROUPS.holds(pid), "dropped");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn an_attached_group_is_listed_with_its_leaders_identity() {
        let (_child, _group, pid) = grouped();
        let listed = LIVE_GROUPS
            .lock()
            .groups
            .iter()
            .find(|(_, group)| group.pgid == pid)
            .and_then(|(_, group)| group.leader);
        assert_eq!(listed, Some(lease_of(pid).expect("running")));
    }

    /// Ending returns only once a spawn under way has listed its child, which
    /// is then killed, and no later spawn is let start.
    #[tokio::test]
    async fn ending_waits_for_a_spawn_under_way_and_refuses_the_next() {
        let groups = LiveGroups::new();
        let spawning = groups.spawning().expect("not ended");
        let (mut child, mut group, pid) = grouped();
        group.release().expect("release");
        std::thread::scope(|scope| {
            let ending = scope.spawn(|| groups.end(|| {}));
            while !groups.lock().ended {
                std::thread::yield_now();
            }
            // Ending that did not wait is over well within this.
            std::thread::sleep(Duration::from_millis(100));
            assert!(!ending.is_finished(), "ended with a spawn under way");
            groups.add(LiveGroup {
                pgid: pid,
                leader: None,
            });
            let over = std::time::Instant::now();
            drop(spawning);
            ending.join().expect("ending");
            assert!(
                over.elapsed() < SPAWN_SETTLE_TIMEOUT / 2,
                "ending slept on past the spawn"
            );
        });
        assert_killed(&mut child).await;
        assert!(groups.spawning().is_err());
    }

    async fn assert_killed(child: &mut tokio::process::Child) {
        use std::os::unix::process::ExitStatusExt as _;
        // Less than `sleep` would take to end by itself.
        let status = tokio::time::timeout(Duration::from_secs(30), child.wait())
            .await
            .expect("the child is still running")
            .expect("wait");
        assert_eq!(status.signal(), Some(9), "{status:?}");
    }

    /// A listed pid that now names another process is left alone.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn a_replaced_leader_is_not_killed() {
        let (mut child, mut group, pid) = grouped();
        group.release().expect("release");
        let leader = lease_of(pid).expect("running");
        let groups = LiveGroups::new();
        groups.add(LiveGroup {
            pgid: pid,
            leader: Some(ProcessLease {
                created: leader.created ^ 1,
                ..leader
            }),
        });

        groups.end(|| {});

        // A kill lands well within this.
        tokio::time::timeout(Duration::from_secs(1), child.wait())
            .await
            .expect_err("another process's group was killed");
        groups.add(LiveGroup {
            pgid: pid,
            leader: Some(leader),
        });
        // An ended list kills what it is given.
        assert_killed(&mut child).await;
    }
}
