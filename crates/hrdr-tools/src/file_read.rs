//! The guarded open that file and folder readers share.
//!
//! Each open takes the same order of checks: the jailed form check and guarded
//! walk, `check_read` on the canonical path, a non-blocking open of that
//! canonical path (never the typed one; a regular file or directory only, never
//! a FIFO or device), the secret-file guard on files, and the opened-handle
//! swap guard. The folder open takes the same order without the secret-file
//! guard. A directory listing has its own twin with the same guard order,
//! shared by `ls` and attachment directory listings.

use std::fs::File;
#[cfg(unix)]
use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};

#[cfg(not(target_os = "linux"))]
use crate::paths::file_identity;
use crate::paths::guard_not_swapped_canon;
#[cfg(not(target_os = "linux"))]
use crate::paths::path_identity;
use crate::{SandboxPolicy, display_path, guard_secret_reason, resolve_under};

/// Why an open failed, for callers that distinguish a missing mention (left
/// quiet) from an existing path that could not be attached (reported).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadPathErrorKind {
    Missing,
    NotRegularFile,
    NotDirectory,
}

#[derive(Debug)]
struct ReadPathError {
    kind: ReadPathErrorKind,
    message: String,
}

impl std::fmt::Display for ReadPathError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ReadPathError {}

/// Whether an open error means the named path is absent (for mention quiet) —
/// including `NotADirectory`, an invalid file name, and a name too long for the
/// filesystem.
fn is_missing_io_error(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory | io::ErrorKind::InvalidFilename
    ) {
        return true;
    }
    #[cfg(unix)]
    if err.raw_os_error() == Some(libc::ENAMETOOLONG) {
        return true;
    }
    #[cfg(windows)]
    if matches!(err.raw_os_error(), Some(123 | 161 | 206)) {
        // ERROR_INVALID_NAME, ERROR_BAD_PATHNAME, ERROR_FILENAME_EXCED_RANGE
        return true;
    }
    false
}

fn classify_io_error(err: &io::Error) -> Option<ReadPathErrorKind> {
    is_missing_io_error(err).then_some(ReadPathErrorKind::Missing)
}

fn read_path_error(kind: ReadPathErrorKind, message: String) -> anyhow::Error {
    anyhow::Error::new(ReadPathError { kind, message })
}

/// Whether `err` means the named path does not exist (as opposed to refused,
/// unreadable or the wrong type). A refused path that does not exist also counts
/// as missing, so a mention of it stays quiet.
pub fn is_missing_read_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ReadPathError>()
        .is_some_and(|e| e.kind == ReadPathErrorKind::Missing)
}

/// Whether `err` means the path exists but is not a directory.
pub fn is_not_a_directory_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ReadPathError>()
        .is_some_and(|e| e.kind == ReadPathErrorKind::NotDirectory)
}

/// Whether `err` means the opened path exists but is not a regular file.
pub fn is_not_a_regular_file_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ReadPathError>()
        .is_some_and(|e| e.kind == ReadPathErrorKind::NotRegularFile)
}

enum OpenError {
    /// On Windows the handle opened the reparse point itself: a link was in
    /// the path's last component.
    #[cfg_attr(
        not(windows),
        allow(
            dead_code,
            reason = "the Unix open refuses a last-component link with ELOOP instead"
        )
    )]
    Link,
    Io(io::Error),
}

/// Open `path` without following a link in its last component.
#[cfg(unix)]
fn open_no_follow(path: &Path) -> Result<File, OpenError> {
    use std::os::unix::fs::OpenOptionsExt;
    // `O_NONBLOCK` keeps the open of a FIFO or device from blocking (it has no
    // effect on a regular file's reads and stays on the handle); `O_NOCTTY`
    // stops a tty device from becoming the controlling terminal; `O_NOFOLLOW`
    // refuses a link swapped into the last component after the path was checked.
    let mut opts = OpenOptions::new();
    opts.read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_NOFOLLOW);
    opts.open(path).map_err(OpenError::Io)
}

/// Whether an open with `FILE_FLAG_OPEN_REPARSE_POINT` should be redone without
/// the flag: the handle opened a reparse point that is not a link (a cloud
/// placeholder or deduplicated file), whose content is behind the reparse stub.
#[cfg(any(windows, test))]
fn reopen_without_reparse_flag(has_reparse_attribute: bool, is_link: bool) -> bool {
    has_reparse_attribute && !is_link
}

/// Whether `path` is a Windows device-namespace path (`\\.\…`, a `\\?\…` path
/// whose next component is not a local drive, `UNC` or `Volume{…}`, or a pipe
/// spelled as a share: `\\<host>\pipe\…` or `\\?\UNC\<host>\pipe\…`), `/`
/// accepted as a separator and names compared without case.
#[cfg(any(windows, test))]
pub(crate) fn is_windows_device_path(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    let sep = |b: u8| b == b'/' || b == b'\\';
    if bytes.len() >= 4 && sep(bytes[0]) && sep(bytes[1]) {
        if bytes[2] == b'.' && sep(bytes[3]) {
            return true;
        }
        if bytes[2] == b'?' && sep(bytes[3]) {
            let after = &bytes[4..];
            if !crate::sandbox::verbatim_prefix_is_local(after) {
                return true;
            }
            return after.len() >= 4
                && after[..3].eq_ignore_ascii_case(b"UNC")
                && sep(after[3])
                && unc_names_pipe_share(&after[4..], false);
        }
        return unc_names_pipe_share(&bytes[2..], true);
    }
    false
}

/// Whether a UNC body (`<host>\<share>[\…]`) names the `pipe` share, which
/// Windows resolves as the named-pipe namespace rather than a filesystem share.
/// A non-verbatim share component may carry trailing dots or spaces, which
/// Windows trims (`\\host\pipe.\x` names the pipe share); a verbatim
/// `\\?\UNC\…` path is not trimmed.
#[cfg(any(windows, test))]
fn unc_names_pipe_share(body: &[u8], trim_trailing_dots_and_spaces: bool) -> bool {
    let mut parts = body
        .split(|&b| b == b'/' || b == b'\\')
        .filter(|part| !part.is_empty());
    let Some(_host) = parts.next() else {
        return false;
    };
    parts.next().is_some_and(|share| {
        let share = if trim_trailing_dots_and_spaces {
            let end = share
                .iter()
                .rposition(|&b| b != b'.' && b != b' ')
                .map_or(0, |i| i + 1);
            &share[..end]
        } else {
            share
        };
        share.eq_ignore_ascii_case(b"pipe")
    })
}

#[cfg(windows)]
fn device_path_refusal(label: &str) -> anyhow::Error {
    anyhow::anyhow!("can't open {label}: refusing a device path")
}

#[cfg(windows)]
fn open_no_follow(path: &Path) -> Result<File, OpenError> {
    use std::os::windows::fs::MetadataExt;

    /// `FILE_ATTRIBUTE_REPARSE_POINT` (winnt.h).
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    // `FILE_FLAG_OPEN_REPARSE_POINT` opens the reparse point itself instead of
    // its target; the handle's own metadata then says whether it is a link or
    // another reparse point that must be reopened without the flag.
    let file = crate::paths::open_read_options_no_follow()
        .open(path)
        .map_err(OpenError::Io)?;
    let metadata = file.metadata().map_err(OpenError::Io)?;
    let is_link = metadata.file_type().is_symlink();
    if is_link {
        return Err(OpenError::Link);
    }
    let has_reparse_attribute = metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    if reopen_without_reparse_flag(has_reparse_attribute, is_link) {
        return crate::paths::open_read_options()
            .open(path)
            .map_err(OpenError::Io);
    }
    Ok(file)
}

#[cfg(not(any(unix, windows)))]
fn open_no_follow(path: &Path) -> Result<File, OpenError> {
    File::open(path).map_err(OpenError::Io)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OpenKind {
    File,
    Dir,
}

struct CheckedReadPath {
    shown: PathBuf,
    label: String,
    canon: PathBuf,
}

fn changed_while_opening(label: &str) -> anyhow::Error {
    anyhow::anyhow!("{label} changed while it was being opened — re-read the file")
}

fn check_read_path(
    policy: &SandboxPolicy,
    cwd: &Path,
    path: &Path,
    unix_style_paths: bool,
) -> anyhow::Result<CheckedReadPath> {
    let shown = resolve_under(cwd, path);
    let label = display_path(&shown, unix_style_paths);
    #[cfg(windows)]
    if is_windows_device_path(path) || is_windows_device_path(&shown) {
        return Err(device_path_refusal(&label));
    }
    let canon = policy.canonicalize_read(&shown, cwd, unix_style_paths)?;
    #[cfg(windows)]
    if is_windows_device_path(&canon) {
        return Err(device_path_refusal(&label));
    }
    if let Err(e) = policy.check_read(&canon, &shown, unix_style_paths) {
        if std::fs::symlink_metadata(&canon).is_err_and(|err| is_missing_io_error(&err)) {
            return Err(read_path_error(ReadPathErrorKind::Missing, e.to_string()));
        }
        return Err(e);
    }
    Ok(CheckedReadPath {
        shown,
        label,
        canon,
    })
}

fn open_checked_path(
    policy: &SandboxPolicy,
    cwd: &Path,
    checked: CheckedReadPath,
    unix_style_paths: bool,
    kind: OpenKind,
) -> anyhow::Result<(File, PathBuf)> {
    let CheckedReadPath {
        shown,
        label,
        canon,
    } = checked;
    let file = match open_no_follow(&canon) {
        Ok(file) => file,
        Err(err) => {
            let e = match err {
                OpenError::Link => return Err(changed_while_opening(&label)),
                OpenError::Io(e) => e,
            };
            #[cfg(unix)]
            if e.raw_os_error() == Some(libc::ELOOP)
                && std::fs::symlink_metadata(&canon).is_ok_and(|m| m.file_type().is_symlink())
            {
                return Err(changed_while_opening(&label));
            }
            let message = format!("can't open {label}: {e}");
            return Err(
                if classify_io_error(&e) == Some(ReadPathErrorKind::Missing) {
                    read_path_error(ReadPathErrorKind::Missing, message)
                } else {
                    anyhow::anyhow!(message)
                },
            );
        }
    };
    let metadata = file
        .metadata()
        .map_err(|e| anyhow::anyhow!("can't stat {label}: {e}"))?;
    match kind {
        OpenKind::File if !metadata.file_type().is_file() => {
            return Err(read_path_error(
                ReadPathErrorKind::NotRegularFile,
                format!("not a regular file: {label}"),
            ));
        }
        OpenKind::Dir if !metadata.file_type().is_dir() => {
            return Err(read_path_error(
                ReadPathErrorKind::NotDirectory,
                format!("not a directory: {label}"),
            ));
        }
        _ => {}
    }
    if kind == OpenKind::File {
        guard_secret_reason(&canon, &shown, unix_style_paths)?;
    }
    let resolves_to_itself = policy
        .canonicalize_read(&canon, cwd, unix_style_paths)
        .is_ok_and(|still| still == canon);
    if !resolves_to_itself {
        return Err(changed_while_opening(&label));
    }
    guard_not_swapped_canon(&file, &canon, &shown, unix_style_paths)?;
    Ok((file, canon))
}

fn open_read_path(
    policy: &SandboxPolicy,
    cwd: &Path,
    path: &Path,
    unix_style_paths: bool,
    kind: OpenKind,
) -> anyhow::Result<(File, PathBuf)> {
    let checked = check_read_path(policy, cwd, path, unix_style_paths)?;
    open_checked_path(policy, cwd, checked, unix_style_paths, kind)
}

/// Open a file path for reading under `policy` and return the open handle and
/// the **canonical path that was checked and opened** (not the path as typed —
/// messages keep the typed path). Refuses, in order: a jailed path whose form
/// is a UNC/device/drive-relative/colon form or a link target with such a form
/// (before any filesystem call), a canonical path outside the readable roots, a
/// non-regular file (checked on the opened handle, with the open itself
/// non-blocking on Unix so a FIFO cannot hang it), a secret/credential file,
/// and a path swapped after open.
pub fn open_read_file(
    policy: &SandboxPolicy,
    cwd: &Path,
    path: impl AsRef<Path>,
    unix_style_paths: bool,
) -> anyhow::Result<(File, PathBuf)> {
    open_read_path(policy, cwd, path.as_ref(), unix_style_paths, OpenKind::File)
}

/// Open a directory path for listing under `policy`, with the same guard order
/// as [`open_read_file`] except the secret check (the caller decides: `ls` has
/// none, `@dir` refuses only the whole-directory rules). Returns the open
/// directory handle and the **canonical path that was checked and opened**.
pub fn open_read_dir(
    policy: &SandboxPolicy,
    cwd: &Path,
    path: impl AsRef<Path>,
    unix_style_paths: bool,
) -> anyhow::Result<(File, PathBuf)> {
    open_read_path(policy, cwd, path.as_ref(), unix_style_paths, OpenKind::Dir)
}

/// One entry of a directory listing, its name and type.
pub(crate) struct DirEntryInfo {
    pub name: String,
    pub is_dir: bool,
    pub is_symlink: bool,
}

/// List a directory through its open handle (bounded to what it names, never
/// listing a path that was swapped after the open).
///
/// On Linux the listing goes through `/proc/self/fd/N`, the handle itself.
/// Elsewhere it lists the canonical path and compares that path's identity
/// with the handle again afterwards, discarding the listing on a mismatch.
pub(crate) fn list_open_dir(
    handle: &File,
    canon: &Path,
    shown: &Path,
    unix_style_paths: bool,
) -> anyhow::Result<Vec<DirEntryInfo>> {
    let label = display_path(shown, unix_style_paths);
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let _ = canon;
        let fd_path = PathBuf::from(format!("/proc/self/fd/{}", handle.as_raw_fd()));
        let rd =
            std::fs::read_dir(&fd_path).map_err(|e| anyhow::anyhow!("can't list {label}: {e}"))?;
        collect_dir(rd).map_err(|e| anyhow::anyhow!("can't list {label}: {e}"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let same_handle_and_path = || {
            matches!(
                (file_identity(handle), path_identity(canon)),
                (Ok(a), Ok(b)) if a == b
            )
        };
        let rd = match std::fs::read_dir(canon) {
            Ok(rd) => rd,
            Err(e) => {
                if !same_handle_and_path() {
                    anyhow::bail!("{label} changed while it was being listed — list it again");
                }
                return Err(anyhow::anyhow!("can't list {label}: {e}"));
            }
        };
        let entries = collect_dir(rd).map_err(|e| anyhow::anyhow!("can't list {label}: {e}"))?;
        if !same_handle_and_path() {
            anyhow::bail!("{label} changed while it was being listed — list it again");
        }
        Ok(entries)
    }
}

fn collect_dir(rd: std::fs::ReadDir) -> io::Result<Vec<DirEntryInfo>> {
    let mut out = Vec::new();
    for entry in rd {
        let entry = entry?;
        let (is_dir, is_symlink) = match entry.file_type() {
            Ok(t) => (t.is_dir(), t.is_symlink()),
            Err(_) => (false, false),
        };
        out.push(DirEntryInfo {
            name: entry.file_name().to_string_lossy().into_owned(),
            is_dir,
            is_symlink,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use serde_json::json;

    use crate::{ReadTool, SandboxMode, Tool, ToolContext, tools::LsTool};

    fn jail_policy(root: &Path) -> SandboxPolicy {
        SandboxPolicy {
            mode: SandboxMode::Jail,
            writable_roots: Vec::new(),
            dropped_default_roots: Vec::new(),
            readable_roots: vec![crate::canonicalize_nearest(root)],
            cache_roots: Vec::new(),
            wrap_tool_results: false,
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Outcome {
        Ok,
        Missing,
        NotRegular,
        NotDirectory,
        Refused,
    }

    fn classify_error(err: &anyhow::Error) -> Outcome {
        let text = err.to_string();
        if is_missing_read_error(err) {
            Outcome::Missing
        } else if is_not_a_directory_error(err) {
            Outcome::NotDirectory
        } else if is_not_a_regular_file_error(err) {
            Outcome::NotRegular
        } else if text.contains("sandbox: refusing to read") || text.contains("refusing to read") {
            Outcome::Refused
        } else {
            panic!("unclassified read error: {text}")
        }
    }

    async fn read_tool_outcome(policy: &SandboxPolicy, cwd: &Path, rel: &str) -> Outcome {
        let mut ctx = ToolContext::new(cwd.to_path_buf());
        ctx.sandbox = Arc::new(policy.clone());
        match ReadTool.execute(json!({"path": rel}), &ctx).await {
            Ok(_) => Outcome::Ok,
            Err(err) => classify_error(&err),
        }
    }

    async fn ls_tool_outcome(policy: &SandboxPolicy, cwd: &Path, rel: &str) -> Outcome {
        let mut ctx = ToolContext::new(cwd.to_path_buf());
        ctx.sandbox = Arc::new(policy.clone());
        match LsTool.execute(json!({"path": rel}), &ctx).await {
            Ok(_) => Outcome::Ok,
            Err(err) => classify_error(&err),
        }
    }

    fn open_file_outcome(policy: &SandboxPolicy, cwd: &Path, rel: &str) -> Outcome {
        match open_read_file(policy, cwd, rel, true) {
            Ok(_) => Outcome::Ok,
            Err(err) => classify_error(&err),
        }
    }

    fn attach_file_outcome(policy: &SandboxPolicy, cwd: &Path, rel: &str) -> Outcome {
        match crate::read_attach_file(policy, rel, cwd, None, true) {
            Ok(_) => Outcome::Ok,
            Err(err) => classify_error(&err),
        }
    }

    fn attach_media_outcome(policy: &SandboxPolicy, cwd: &Path, rel: &str) -> Outcome {
        match crate::read_attach_media(policy, rel, cwd, true) {
            Ok(_) => Outcome::Ok,
            Err(err) => classify_error(&err),
        }
    }

    fn open_dir_outcome(policy: &SandboxPolicy, cwd: &Path, rel: &str) -> Outcome {
        match open_read_dir(policy, cwd, rel, true) {
            Ok(_) => Outcome::Ok,
            Err(err) => classify_error(&err),
        }
    }

    fn attach_dir_outcome(policy: &SandboxPolicy, cwd: &Path, rel: &str) -> Outcome {
        match crate::read_attach_dir(policy, rel, cwd, true) {
            Ok(_) => Outcome::Ok,
            Err(err) => classify_error(&err),
        }
    }

    async fn table_outcomes(
        policy: &SandboxPolicy,
        root: &Path,
        rel: &str,
    ) -> Vec<(&'static str, Outcome)> {
        vec![
            ("open_read_file", open_file_outcome(policy, root, rel)),
            ("read", read_tool_outcome(policy, root, rel).await),
            ("read_attach_file", attach_file_outcome(policy, root, rel)),
            ("read_attach_media", attach_media_outcome(policy, root, rel)),
        ]
    }

    async fn read_dir_table_outcomes(
        policy: &SandboxPolicy,
        root: &Path,
        rel: &str,
    ) -> Vec<(&'static str, Outcome)> {
        vec![
            ("open_read_dir", open_dir_outcome(policy, root, rel)),
            ("ls", ls_tool_outcome(policy, root, rel).await),
            ("read_attach_dir", attach_dir_outcome(policy, root, rel)),
        ]
    }

    #[test]
    fn a_reparse_point_that_is_not_a_link_is_reopened_without_the_reparse_flag() {
        assert!(reopen_without_reparse_flag(true, false));
        assert!(!reopen_without_reparse_flag(true, true));
        assert!(!reopen_without_reparse_flag(false, false));
        assert!(!reopen_without_reparse_flag(false, true));
    }

    #[test]
    fn windows_device_namespace_paths_are_recognised() {
        for path in [
            r"\\.\pipe\name",
            r"\\.\PhysicalDrive0",
            r"\\.\C:\x",
            "//./C:/x",
            r"\\?\pipe\x",
            r"\\?\PhysicalDrive0",
            r"\\?\GLOBALROOT\Device\x",
            "//?/pipe/x",
            r"\\localhost\pipe\x",
            "//localhost/pipe/x",
            r"\\LOCALHOST\PIPE\x",
            r"\\host\pipe.\x",
            r"\\host\pipe \x",
            r"\\?\UNC\localhost\pipe\x",
            "//?/unc/localhost/Pipe/x",
            r"\\?\UNC\localhost\pipe",
        ] {
            assert!(
                is_windows_device_path(Path::new(path)),
                "{path} is a device-namespace path"
            );
        }
        for path in [
            r"C:\allowed\file",
            r"\\server\share\file",
            r"\\server\share\pipe",
            r"\\?\C:\x",
            r"\\?\C:\allowed\file",
            r"\\?\UNC\s\h\x",
            r"\\?\unc\s\h",
            r"\\?\UNC\server\share\file",
            r"\\?\UNC\host\pipe.\x",
            r"\\?\UNC\host\pipe \x",
            r"\\?\Volume{1}\x",
            r"\\.x",
            r"relative\file",
            r".",
        ] {
            assert!(
                !is_windows_device_path(Path::new(path)),
                "{path} is not a device-namespace path"
            );
        }
    }

    #[tokio::test]
    async fn every_file_caller_agrees_on_the_path_table_jailed_and_not() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let outside_dir = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(root.join("inside.txt"), "inside").unwrap();
        let outside = outside_dir.join("outside.txt");
        std::fs::write(&outside, "outside").unwrap();
        std::fs::write(root.join(".env"), "TOKEN=secret").unwrap();
        let link_out = root.join("link.txt");
        let have_link = hrdr_test_support::symlink_or_skip(&outside, &link_out);

        // (relative path, jailed outcome, unconfined outcome)
        let mut table: Vec<(&str, Outcome, Outcome)> = vec![
            ("inside.txt", Outcome::Ok, Outcome::Ok),
            ("../outside/outside.txt", Outcome::Refused, Outcome::Ok),
            (".env", Outcome::Refused, Outcome::Refused),
            ("missing.txt", Outcome::Missing, Outcome::Missing),
        ];
        if have_link {
            table.push(("link.txt", Outcome::Refused, Outcome::Ok));
        }
        // A FIFO must be refused without blocking on the open. The whole
        // outcome collection is spawned so the bound sits around the FIRST
        // open, not a repeat of it.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let fifo = root.join("fifo");
            let cpath = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
            // SAFETY: cpath is a live NUL-terminated path and mkfifo has no other preconditions.
            assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
            table.push(("fifo", Outcome::NotRegular, Outcome::NotRegular));
        }

        let jail = jail_policy(&root);
        let free = SandboxPolicy::unconfined();
        for (rel, jailed, unconfined) in table {
            for (mode, policy, expected) in [("jail", &jail, jailed), ("none", &free, unconfined)] {
                let outcomes = if rel == "fifo" {
                    let (tx, rx) = std::sync::mpsc::channel();
                    let policy = policy.clone();
                    let root = root.clone();
                    let rel = rel.to_string();
                    std::thread::spawn(move || {
                        let rt = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .unwrap();
                        let _ = tx.send(rt.block_on(table_outcomes(&policy, &root, &rel)));
                    });
                    rx.recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap_or_else(|_| panic!("a FIFO open must not block"))
                } else {
                    table_outcomes(policy, &root, rel).await
                };
                for (caller, got) in outcomes {
                    assert_eq!(got, expected, "{caller} on {rel:?} in {mode} mode");
                }
            }
        }
    }

    #[tokio::test]
    async fn every_directory_caller_agrees_on_the_directory_table_jailed_and_not() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let outside_dir = dir.path().join("outside-dir");
        std::fs::create_dir_all(root.join("inside-dir")).unwrap();
        std::fs::create_dir_all(root.join("src/identity")).unwrap();
        std::fs::create_dir_all(root.join("certs.key")).unwrap();
        std::fs::create_dir_all(root.join("bundle.pem")).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::create_dir_all(root.join(".ssh")).unwrap();
        std::fs::write(root.join(".ssh/id_ed25519"), "PRIVATE KEY").unwrap();
        let link_out = root.join("link-dir");
        let have_link = hrdr_test_support::symlink_or_skip(&outside_dir, &link_out);

        let mut table: Vec<(&str, Outcome, Outcome)> = vec![
            ("inside-dir", Outcome::Ok, Outcome::Ok),
            ("src/identity", Outcome::Ok, Outcome::Ok),
            ("certs.key", Outcome::Ok, Outcome::Ok),
            ("bundle.pem", Outcome::Ok, Outcome::Ok),
            ("../outside-dir", Outcome::Refused, Outcome::Ok),
            ("missing-dir", Outcome::Missing, Outcome::Missing),
        ];
        if have_link {
            table.push(("link-dir", Outcome::Refused, Outcome::Ok));
        }

        let jail = jail_policy(&root);
        let free = SandboxPolicy::unconfined();
        for (rel, jailed, unconfined) in table {
            for (mode, policy, expected) in [("jail", &jail, jailed), ("none", &free, unconfined)] {
                for (caller, got) in read_dir_table_outcomes(policy, &root, rel).await {
                    assert_eq!(got, expected, "{caller} on {rel:?} in {mode} mode");
                }
            }
        }

        // `ls` gets no secret check; `@dir` refuses only the whole-directory
        // rules (.ssh, .gnupg, .password-store).
        for (mode, policy) in [("jail", &jail), ("none", &free)] {
            for (caller, got) in read_dir_table_outcomes(policy, &root, ".ssh").await {
                let expected = if caller == "read_attach_dir" {
                    Outcome::Refused
                } else {
                    Outcome::Ok
                };
                assert_eq!(got, expected, "{caller} on .ssh in {mode} mode");
            }
        }
    }

    /// Both swaps the guarded open must catch when they happen after the check
    /// and before the open: the last component replaced by a link (to `.env`
    /// outside jail, to an outside file in jail) and a parent folder replaced
    /// by a link to a directory outside.
    #[test]
    fn a_swap_between_check_and_open_is_refused() {
        for jailed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("root");
            let outside = dir.path().join("outside");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(root.join("notes.txt"), "safe").unwrap();
            std::fs::write(root.join(".env"), "TOKEN=secret").unwrap();
            let outside_file = outside.join("out.txt");
            std::fs::write(&outside_file, "outside").unwrap();
            let target = if jailed {
                outside_file.clone()
            } else {
                root.join(".env")
            };
            let policy = if jailed {
                jail_policy(&root)
            } else {
                SandboxPolicy::unconfined()
            };

            let checked = check_read_path(&policy, &root, Path::new("notes.txt"), true).unwrap();
            std::fs::remove_file(root.join("notes.txt")).unwrap();
            if hrdr_test_support::symlink_or_skip(&target, &root.join("notes.txt")) {
                let err = open_checked_path(&policy, &root, checked, true, OpenKind::File)
                    .expect_err("a last-component swap must be refused")
                    .to_string();
                assert!(
                    err.contains("changed while it was being opened"),
                    "jailed={jailed} last-component swap: {err}"
                );
            }

            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("root");
            let outside = dir.path().join("outside");
            std::fs::create_dir_all(root.join("sub")).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(root.join("sub/notes.txt"), "safe").unwrap();
            std::fs::write(outside.join("notes.txt"), "outside").unwrap();
            let policy = if jailed {
                jail_policy(&root)
            } else {
                SandboxPolicy::unconfined()
            };
            let checked =
                check_read_path(&policy, &root, Path::new("sub/notes.txt"), true).unwrap();
            std::fs::rename(root.join("sub"), root.join("sub-moved")).unwrap();
            if hrdr_test_support::symlink_or_skip(&outside, &root.join("sub")) {
                let err = open_checked_path(&policy, &root, checked, true, OpenKind::File)
                    .expect_err("a parent-folder swap must be refused")
                    .to_string();
                assert!(
                    err.contains("changed while it was being opened"),
                    "jailed={jailed} parent-folder swap: {err}"
                );
            }
        }
    }

    /// The open itself refuses a link in the last component (Unix `O_NOFOLLOW`,
    /// Windows `FILE_FLAG_OPEN_REPARSE_POINT` plus the link seen on the handle),
    /// before any later re-check can catch it.
    #[test]
    fn the_open_does_not_follow_a_link_in_its_last_component() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        std::fs::write(&target, "secret").unwrap();
        let link = dir.path().join("link.txt");
        if !hrdr_test_support::symlink_or_skip(&target, &link) {
            return;
        }
        assert!(
            open_no_follow(&link).is_err(),
            "a final-component link must not be followed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn reading_a_fifo_does_not_block_and_is_refused() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo");
        let cpath = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: cpath is a live NUL-terminated path and mkfifo has no other preconditions.
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        let policy = SandboxPolicy::unconfined();
        let (tx, rx) = std::sync::mpsc::channel();
        let root = dir.path().to_path_buf();
        std::thread::spawn(move || {
            let _ = tx.send(open_file_outcome(&policy, &root, "fifo"));
        });
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(2)),
            Ok(Outcome::NotRegular)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_to_a_device_is_refused_without_reading_it() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("device-link");
        if !hrdr_test_support::symlink_or_skip(Path::new("/dev/zero"), &link) {
            return;
        }
        let policy = SandboxPolicy::unconfined();
        let (tx, rx) = std::sync::mpsc::channel();
        let root = dir.path().to_path_buf();
        std::thread::spawn(move || {
            let _ = tx.send(open_file_outcome(&policy, &root, "device-link"));
        });
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(2)),
            Ok(Outcome::NotRegular)
        );
    }

    /// A readable root reached through a link must open by its usual path: the
    /// overflow file under a linked temp folder (macOS `/var` -> `/private/var`).
    /// The link sits outside the working directory, as a real linked temp root does.
    #[test]
    fn a_read_under_a_linked_temp_folder_opens_by_its_usual_path() {
        let real = tempfile::tempdir().unwrap();
        let holder = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let linked = holder.path().join("linked-temp");
        if !hrdr_test_support::symlink_or_skip(real.path(), &linked) {
            return;
        }
        std::fs::write(real.path().join("spill.txt"), "spilled").unwrap();
        let policy = SandboxPolicy {
            mode: SandboxMode::Jail,
            writable_roots: Vec::new(),
            dropped_default_roots: Vec::new(),
            readable_roots: vec![crate::canonicalize_nearest(real.path())],
            cache_roots: Vec::new(),
            wrap_tool_results: false,
        };
        let path = linked.join("spill.txt");
        let (mut file, canon) = open_read_file(&policy, cwd.path(), &path, true).unwrap();
        assert_eq!(
            canon,
            crate::canonicalize_nearest(&real.path().join("spill.txt"))
        );
        let mut text = String::new();
        std::io::Read::read_to_string(&mut file, &mut text).unwrap();
        assert_eq!(text, "spilled");
    }

    /// A skill folder granted through a link stays readable by its usual path.
    #[test]
    fn a_linked_skills_folder_is_readable_by_its_usual_path() {
        let skills = tempfile::tempdir().unwrap();
        let holder = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(skills.path().join("ship")).unwrap();
        std::fs::write(skills.path().join("ship/SKILL.md"), "procedure").unwrap();
        let linked = holder.path().join("skills");
        if !hrdr_test_support::symlink_or_skip(skills.path(), &linked) {
            return;
        }
        let mut policy = SandboxPolicy::for_agent(SandboxMode::Jail, cwd.path(), &[]);
        policy.allow_read(vec![linked.clone()]);
        let (mut file, canon) =
            open_read_file(&policy, cwd.path(), linked.join("ship/SKILL.md"), true).unwrap();
        assert!(canon.ends_with("SKILL.md"), "{canon:?}");
        let mut text = String::new();
        std::io::Read::read_to_string(&mut file, &mut text).unwrap();
        assert_eq!(text, "procedure");
    }

    /// A session folder behind two links is still the readable root of its cwd.
    #[test]
    fn a_session_folder_behind_two_links_opens_by_its_usual_path() {
        let session = tempfile::tempdir().unwrap();
        let holder = tempfile::tempdir().unwrap();
        std::fs::write(session.path().join("notes.md"), "hello").unwrap();
        let one = holder.path().join("one");
        let two = holder.path().join("two");
        if !hrdr_test_support::symlink_or_skip(session.path(), &one)
            || !hrdr_test_support::symlink_or_skip(&one, &two)
        {
            return;
        }
        let policy = SandboxPolicy::for_agent(SandboxMode::Jail, &two, &[]);
        let (mut file, canon) = open_read_file(&policy, &two, "notes.md", true).unwrap();
        assert_eq!(
            canon,
            crate::canonicalize_nearest(&session.path().join("notes.md"))
        );
        let mut text = String::new();
        std::io::Read::read_to_string(&mut file, &mut text).unwrap();
        assert_eq!(text, "hello");
    }

    /// The listing follows the open handle: on Linux it reaches the opened
    /// directory through `/proc/self/fd/N` after a rename; elsewhere the
    /// canonical path no longer matches the handle and the listing is discarded.
    #[cfg(unix)]
    #[test]
    fn listing_follows_the_open_handle_and_discards_a_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("entry.txt"), "x").unwrap();
        let policy = SandboxPolicy::unconfined();
        let (handle, canon) = open_read_dir(&policy, dir.path(), &sub, true).unwrap();
        let moved = dir.path().join("moved");
        std::fs::rename(&sub, &moved).unwrap();
        let result = list_open_dir(&handle, &canon, &sub, true);
        #[cfg(target_os = "linux")]
        {
            let entries = result.expect("the open handle still names the directory");
            assert!(
                entries.iter().any(|entry| entry.name == "entry.txt"),
                "{:?}",
                entries.iter().map(|e| &e.name).collect::<Vec<_>>()
            );
        }
        #[cfg(not(target_os = "linux"))]
        {
            let err = result
                .err()
                .expect("a path whose identity no longer matches is discarded")
                .to_string();
            assert!(err.contains("changed while it was being listed"), "{err}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_collapses_dotdot_before_following_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(outside.join("deep")).unwrap();
        std::fs::write(root.join("evil"), "inside").unwrap();
        std::fs::write(outside.join("evil"), "outside").unwrap();
        let link = root.join("a");
        if !hrdr_test_support::symlink_or_skip(&outside.join("deep"), &link) {
            return;
        }
        let policy = jail_policy(&root);
        let (mut file, canon) = open_read_file(&policy, &root, r"a\..\evil", true).unwrap();
        assert!(canon.ends_with("evil"), "{canon:?}");
        let mut text = String::new();
        std::io::Read::read_to_string(&mut file, &mut text).unwrap();
        assert_eq!(
            text, "inside",
            "a\\..\\evil names root\\evil, not through `a`"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_drive_relative_form_and_link_targets_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("evil"), "x").unwrap();
        let policy = jail_policy(&root);
        for rel in ["Z:foo", r"sub\Z:foo"] {
            let err = open_read_file(&policy, &root, rel, true).unwrap_err();
            let text = err.to_string();
            assert!(
                crate::is_read_form_refusal(&err),
                "{rel} must be refused by form: {text}"
            );
            assert!(
                text.contains("sandbox: refusing to read"),
                "{rel} must be refused by form: {text}"
            );
            assert!(
                !text.contains("can't open") && !text.contains("not a regular file"),
                "{rel} must not reach a missing-path error: {text}"
            );
        }
        let link = root.join("link-drive");
        if hrdr_test_support::symlink_or_skip(Path::new(r"Z:foo"), &link) {
            let err = open_read_file(&policy, &root, "link-drive", true).unwrap_err();
            let text = err.to_string();
            assert!(
                crate::is_read_form_refusal(&err),
                "a link target refused by form: {text}"
            );
            assert!(
                text.contains("sandbox: refusing to read"),
                "a link target refused by form: {text}"
            );
            assert!(!text.contains("can't open"), "{text}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_resolves_long_names_and_case_before_the_secret_guard_and_read_check() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("SessionFolder");
        std::fs::create_dir_all(root.join("Inner")).unwrap();
        std::fs::write(root.join("Inner/notes.txt"), "hello").unwrap();
        std::fs::write(root.join("Inner/.env"), "SECRET=1").unwrap();
        let policy = SandboxPolicy::for_agent(SandboxMode::Jail, &root, &[]);

        let variant = dir.path().join("SESSIONFOLDER");
        let (mut file, canon) = open_read_file(&policy, &variant, r"inner\notes.txt", true)
            .expect("a session folder and its child spelled with different case still read");
        assert!(
            canon.to_string_lossy().contains("Inner"),
            "canonical path has the on-disk folder case: {canon:?}"
        );
        let mut text = String::new();
        std::io::Read::read_to_string(&mut file, &mut text).unwrap();
        assert_eq!(text, "hello");

        let secret = root.join("Inner/.env");
        let mut short_tested = false;
        if let Some(short_secret) = short_path(&secret)
            && short_secret != secret
        {
            short_tested = true;
            let err = open_read_file(&policy, &root, &short_secret, true)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("secret/credential"),
                "the short name of .env is resolved before the secret guard: {err}"
            );
        }
        if let Some(short_root) = short_path(&root)
            && short_root != root
        {
            short_tested = true;
            open_read_file(&policy, &short_root, r"Inner\notes.txt", true)
                .expect("a short-name alias of the session folder reads");
        }
        if !short_tested {
            eprintln!("skipping: 8.3 short-name paths are not available on this drive");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_device_path_is_refused_outside_jail_typed_or_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let policy = SandboxPolicy::unconfined();
        let err = open_read_file(&policy, dir.path(), r"\\.\pipe\hrdr-none", true)
            .expect_err("a typed device path is refused")
            .to_string();
        assert!(err.contains("refusing a device path"), "{err}");

        let link = dir.path().join("device-link");
        if hrdr_test_support::symlink_or_skip(Path::new(r"\\.\pipe\hrdr-none"), &link) {
            let err = open_read_file(&policy, dir.path(), "device-link", true)
                .expect_err("a link to a device path is refused")
                .to_string();
            assert!(err.contains("refusing a device path"), "{err}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_device_names_in_the_folder_are_not_found_typed_or_as_a_link_target() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("notes.txt"), "notes").unwrap();
        let policy = jail_policy(&root);
        let err = open_read_file(&policy, &root, "notes.txt.", true).unwrap_err();
        assert!(
            is_missing_read_error(&err),
            "a trailing-dot name is not found in the verbatim walk: {err}"
        );
        for name in ["NUL", "NUL.txt", "COM1", "CON"] {
            let err = open_read_file(&policy, &root, name, true).unwrap_err();
            let text = err.to_string();
            assert!(
                is_missing_read_error(&err),
                "a device name in the folder is simply not found: {name}: {text}"
            );
            let link = root.join("link");
            let _ = std::fs::remove_file(&link);
            if hrdr_test_support::symlink_or_skip(Path::new(name), &link) {
                let err = open_read_file(&policy, &root, "link", true).unwrap_err();
                assert!(
                    is_missing_read_error(&err),
                    "a link to device name {name} is simply not found: {err}"
                );
            }
        }
    }

    /// A junction is a name-surrogate reparse point: `std` reports it as a link
    /// (`symlink_metadata(...).is_symlink()`), and the jailed walk sees it as one
    /// and refuses the outside target through `check_read`. The target is an
    /// ordinary drive path the form rule allows, so the refusal is not a
    /// `ReadFormRefusal`; a junction target only the form rule refuses cannot be
    /// made reliably here.
    #[cfg(windows)]
    #[test]
    fn a_junction_in_the_folder_is_a_link_std_reports_and_the_walk_sees() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("data.txt"), "outside").unwrap();
        let junction = root.join("junction");
        let output = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&junction)
            .arg(&outside)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            std::fs::symlink_metadata(&junction)
                .unwrap()
                .file_type()
                .is_symlink(),
            "std reports a junction as a symlink through the name-surrogate bit"
        );
        let policy = jail_policy(&root);
        let err = open_read_file(&policy, &root, "junction/data.txt", true).unwrap_err();
        // The target is an ordinary drive path the form rule allows, so the
        // refusal comes from `check_read`; a junction target only the form rule
        // refuses cannot be made reliably here. This pins that std reports the
        // junction as a link and that the walk sees it (refusing the outside).
        assert!(
            err.to_string().contains("sandbox: refusing to read"),
            "{err}"
        );
    }

    #[cfg(windows)]
    fn short_path(path: &Path) -> Option<PathBuf> {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut buf = vec![0u16; 32768];
        // SAFETY: `wide` is NUL-terminated and `buf` is a live buffer of `buf.len()` u16s.
        let n = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetShortPathNameW(
                wide.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as u32,
            )
        };
        if n == 0 || n as usize >= buf.len() {
            return None;
        }
        Some(PathBuf::from(std::ffi::OsString::from_wide(
            &buf[..n as usize],
        )))
    }

    #[tokio::test]
    async fn dot_git_head_is_bounded_and_jailed_not_through_an_outside_link() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

        let mut free = ToolContext::new(root.clone());
        free.sandbox = Arc::new(SandboxPolicy::unconfined());
        let out = ReadTool
            .execute(json!({"path": ".git/HEAD"}), &free)
            .await
            .unwrap();
        assert!(out.contains("ref: refs/heads/main"), "{out}");

        // A sparse file past the read cap is refused before anything is read.
        let huge = std::fs::File::create(root.join(".git/HEAD")).unwrap();
        huge.set_len(crate::tools::MAX_READ_BYTES + 1).unwrap();
        drop(huge);
        let err = ReadTool
            .execute(json!({"path": ".git/HEAD"}), &free)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("over this tool's"), "{err}");

        // In jail a link leaving the folder is refused before it is followed.
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("HEAD"), "ref: refs/heads/outside\n").unwrap();
        std::fs::remove_file(root.join(".git/HEAD")).unwrap();
        if !hrdr_test_support::symlink_or_skip(&outside.join("HEAD"), &root.join(".git/HEAD")) {
            return;
        }
        let mut jailed = ToolContext::new(root.clone());
        jailed.sandbox = Arc::new(jail_policy(&root));
        let err = ReadTool
            .execute(json!({"path": ".git/HEAD"}), &jailed)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("sandbox: refusing to read"), "{err}");
    }
}
