use std::path::PathBuf;

use super::*;

/// Resolve `path` against `base`: absolute paths pass through unchanged, a
/// leading `~` (alone, or followed by a path separator) names the home
/// directory, and other relative paths are joined onto `base`. `~user/x` and
/// `a/~/b` are ordinary relative paths, and so is `~/x` when there is no home
/// directory to expand it to.
pub fn resolve_under(base: &std::path::Path, path: impl AsRef<std::path::Path>) -> PathBuf {
    let path = path.as_ref();
    if let Some(home_path) = path.to_str().and_then(expand_home) {
        return home_path;
    }
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

/// `path` with a leading `~` or `~/` expanded to the home directory, or `None`
/// when it does not start that way or no home directory is set.
fn expand_home(path: &str) -> Option<PathBuf> {
    let rest = path.strip_prefix('~')?;
    let mut chars = rest.chars();
    match chars.next() {
        None => sandbox::home_dir(),
        Some(c) if std::path::is_separator(c) => Some(sandbox::home_dir()?.join(chars.as_str())),
        Some(_) => None,
    }
}

/// Canonicalize `path` by resolving its nearest existing ancestor (the path
/// itself may not exist yet — e.g. a file about to be created) and re-joining
/// the non-existent remainder.
///
/// The result is **normalized**: lexical `..` and `.` components in the
/// unresolved suffix are resolved against the canonical prefix so that the
/// returned path never contains unprocessed `ParentDir` components. This
/// prevents a confinement bypass where a path like
/// `cwd/nonexistent/../../etc/passwd` would pass a `starts_with(cwd)` check
/// despite escaping the working directory. A `..` steps up from where the OS
/// would: on unix from the resolved path before it, so `cwd/link/x/../..`
/// under a symlinked `link` names the link target's parent, not `cwd`.
///
/// A dangling symlink anywhere along the path is resolved to its target, not
/// only in the final position: `cwd/link/file` under a dangling `link` names a
/// path under the link's target, and reporting it under `cwd` would let it pass
/// that same check.
pub fn canonicalize_nearest(path: &std::path::Path) -> PathBuf {
    canonicalize_nearest_bounded(path, MAX_CANON_SYMLINKS)
}

/// How many symlink hops [`canonicalize_nearest`] follows when resolving a
/// dangling symlink by hand. Matches Linux's MAXSYMLINKS.
pub(crate) const MAX_CANON_SYMLINKS: usize = 40;

fn canonicalize_nearest_bounded(path: &std::path::Path, budget: usize) -> PathBuf {
    // A device or share namespace path (including a pipe spelled as a share)
    // must never be opened or passed to `std::fs::canonicalize`, outside jail
    // too: resolving it reaches the device or remote share.
    #[cfg(windows)]
    if crate::file_read::is_windows_device_path(path) {
        return normalize_path(path);
    }
    // `..` steps up from what the path before it names, and the platforms
    // disagree on what that is. Windows resolves it from the text before
    // following any link — as every lookup below does there, and as the walk's
    // lexical fallback does — so it needs nothing more. Unix resolves it from
    // the head as the kernel walks it, through any symlink: `link/x/../..`
    // under `link -> /a/b` is `/a` once a write has created `x`, not the
    // link's own parent. The walk cannot step past a trailing `..` (it has no
    // file name) and would fall back to the text, so settle each one first.
    #[cfg(not(windows))]
    if let Some(at) = path
        .components()
        .position(|c| c == std::path::Component::ParentDir)
        && at > 0
    {
        let head: PathBuf = path.components().take(at).collect();
        let resolved = canonicalize_nearest_bounded(&head, budget);
        let mut next = resolved
            .parent()
            .unwrap_or(resolved.as_path())
            .to_path_buf();
        next.extend(path.components().skip(at + 1));
        return canonicalize_nearest_bounded(&next, budget);
    }
    let mut existing = path;
    let mut rest = Vec::new();
    loop {
        // A dangling symlink can't be canonicalized, but the guard needs to
        // know where it points: a write through it lands at the target. Resolve
        // it by hand, carrying the components below it over; the budget stops a
        // symlink loop (which a write couldn't go through anyway) from
        // recursing forever.
        if budget > 0
            && let Ok(meta) = std::fs::symlink_metadata(existing)
            && meta.file_type().is_symlink()
            && let Ok(target) = std::fs::read_link(existing)
        {
            let mut resolved = if target.is_absolute() {
                target
            } else {
                existing
                    .parent()
                    .unwrap_or_else(|| std::path::Path::new("."))
                    .join(&target)
            };
            for c in rest.iter().rev() {
                resolved.push(c);
            }
            return canonicalize_nearest_bounded(&resolved, budget - 1);
        }
        if let Ok(canon) = existing.canonicalize() {
            let mut out = canon;
            for c in rest.iter().rev() {
                out.push(c);
            }
            return normalize_path(&out);
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                existing = parent;
            }
            _ => return normalize_path(path),
        }
    }
}

/// `path` canonicalized and spelled the way a process sees its own working
/// directory. On Windows that drops the `\\?\` prefix `canonicalize` adds,
/// whenever the plain drive spelling names the same directory: a process
/// started there reports the plain one, and sessions are filed by the cwd
/// string, so a session saved under the verbatim spelling is not found from
/// it. Elsewhere `canonicalize` has no second spelling to choose between.
pub fn canonical_cwd(path: &std::path::Path) -> std::io::Result<PathBuf> {
    Ok(plain_spelling(&path.canonicalize()?))
}

/// The plain spelling of an already canonical `path`, when one exists: on
/// Windows the `C:\…` form a process reports for the directory, dropping the
/// `\\?\` prefix when that names the same folder. Never resolves `path` to
/// another folder; a path with no distinct plain spelling is returned as given.
pub fn plain_spelling(path: &std::path::Path) -> PathBuf {
    plain_spelling_of(path).unwrap_or_else(|| path.to_path_buf())
}

/// The plain spelling handed to a sub-agent, recorded and shown:
/// [`canonical_cwd`] when the path resolves, so a Windows sub-agent gets the
/// plain spelling a process reports, and [`canonicalize_nearest`] for a path
/// that is missing.
pub fn canonical_cwd_or_nearest(path: &std::path::Path) -> PathBuf {
    canonical_cwd(path).unwrap_or_else(|_| canonicalize_nearest(path))
}

#[cfg(windows)]
fn plain_spelling_of(canonical: &std::path::Path) -> Option<PathBuf> {
    use std::path::{
        Component,
        Prefix,
    };

    let mut components = canonical.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return None;
    };
    let Prefix::VerbatimDisk(drive) = prefix.kind() else {
        return None;
    };
    let rest: PathBuf = components
        .filter(|component| !matches!(component, Component::RootDir))
        .collect();
    let plain = PathBuf::from(format!("{}:\\", char::from(drive))).join(rest);
    // A path past MAX_PATH, or a component Win32 would rewrite (a trailing dot
    // or space), only resolves in its verbatim form; keep that one.
    (plain.canonicalize().ok()? == canonical).then_some(plain)
}

#[cfg(not(windows))]
fn plain_spelling_of(_canonical: &std::path::Path) -> Option<PathBuf> {
    None
}

/// Prove `file` is still the object `path` names, closing the TOCTOU window
/// between opening a file and validating where its path points.
///
/// A path-based guard (`guard_secret_read`) and an already-open handle can
/// disagree: a caller opens `notes.txt` while it resolves to `.env`, then the
/// path is repointed at something harmless before the guard canonicalizes it.
/// The guard clears the *new* target while the read proceeds through the handle
/// on the *old* one. Comparing the opened object's identity against the identity
/// the path resolves to now catches that — whatever the swap was made of
/// (symlink, rename, directory substitution).
///
/// Callers must open first, guard second, then call this. The order matters: it
/// is what makes the handle the fixed point and the path the thing under
/// suspicion. `canon` is the canonical path the caller resolved safely (through
/// the jailed read guard), so the comparison does not follow any unchecked
/// symlink a second time.
pub(crate) fn guard_not_swapped_canon(
    file: &std::fs::File,
    canon: &std::path::Path,
    path: &std::path::Path,
    unix_style_paths: bool,
) -> anyhow::Result<()> {
    use anyhow::Context as _;

    let opened = file_identity(file).with_context(|| {
        format!(
            "identifying the opened {}",
            display_path(path, unix_style_paths)
        )
    })?;
    let named = path_identity(canon).with_context(|| {
        format!(
            "identifying the canonical {}",
            display_path(canon, unix_style_paths)
        )
    })?;
    if opened != named {
        anyhow::bail!(
            "{} changed while it was being validated — re-read the file",
            display_path(path, unix_style_paths)
        );
    }
    Ok(())
}

/// A filesystem object's identity, as `(volume, object)`: the pair that is
/// stable across paths and unique per object. `(st_dev, st_ino)` on unix,
/// `(dwVolumeSerialNumber, nFileIndex)` on Windows — the same idea, and the
/// reason [`guard_not_swapped_canon`] can compare a handle against a path at all.
pub(crate) type FileIdentity = (u64, u64);

/// [`FileIdentity`] of an already-open handle — read from the descriptor, never
/// from the path, so it names the object the caller actually holds.
#[cfg(unix)]
pub(crate) fn file_identity(file: &std::fs::File) -> std::io::Result<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    let md = file.metadata()?;
    Ok((md.dev(), md.ino()))
}

/// [`FileIdentity`] of whatever `path` resolves to right now.
#[cfg(unix)]
pub(crate) fn path_identity(path: &std::path::Path) -> std::io::Result<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    let md = std::fs::metadata(path)?;
    Ok((md.dev(), md.ino()))
}

/// Everything Windows will tell us about an open handle in one call.
///
/// `GetFileInformationByHandle` is the Windows analogue of `fstat`, and it is the
/// answer to two different questions asked in this file — which object is this
/// ([`file_identity`]) and how many names does it have
/// ([`hardlink_count`]) — so the raw call lives once. It has to be a raw call:
/// std exposes these fields only through the unstable `windows_by_handle`
/// feature.
#[cfg(windows)]
fn by_handle_info(
    file: &std::fs::File,
) -> std::io::Result<windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION,
        GetFileInformationByHandle,
    };

    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `file` keeps the handle alive across the call, and `info` is a
    // live, correctly aligned out-parameter of exactly the expected type.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(info)
}

/// [`FileIdentity`] of an already-open handle.
///
/// `dwVolumeSerialNumber` plays `st_dev` and the 64-bit file index
/// (`nFileIndexHigh`/`Low`) plays `st_ino`.
#[cfg(windows)]
pub(crate) fn file_identity(file: &std::fs::File) -> std::io::Result<FileIdentity> {
    let info = by_handle_info(file)?;
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Ok((u64::from(info.dwVolumeSerialNumber), index))
}

/// `FILE_FLAG_BACKUP_SEMANTICS` (winbase.h): lets a directory be opened.
#[cfg(windows)]
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

/// Read options for opening a path that may be a file **or a directory**.
///
/// `FILE_FLAG_BACKUP_SEMANTICS` is what lets `CreateFile` open a directory at
/// all: without it a directory open fails, a directory listing cannot open its
/// handle, and opening a directory through the file path reads as a permission
/// error instead of "not a regular file". Kept in one place so the read open
/// and [`path_identity`] cannot disagree about the flag.
#[cfg(windows)]
pub(crate) fn open_read_options() -> std::fs::OpenOptions {
    open_read_options_with(FILE_FLAG_BACKUP_SEMANTICS)
}

/// [`open_read_options`] for opening the last component without following a
/// link: `FILE_FLAG_OPEN_REPARSE_POINT` (winbase.h) makes `CreateFile` return a
/// handle to the reparse point itself; the caller checks the handle's metadata,
/// refuses a link, and reopens a non-link reparse point without the flag.
#[cfg(windows)]
pub(crate) fn open_read_options_no_follow() -> std::fs::OpenOptions {
    /// `FILE_FLAG_OPEN_REPARSE_POINT` (winbase.h).
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    open_read_options_with(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
}

#[cfg(windows)]
fn open_read_options_with(flags: u32) -> std::fs::OpenOptions {
    use std::os::windows::fs::OpenOptionsExt;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).custom_flags(flags);
    opts
}

/// [`FileIdentity`] of whatever `path` resolves to right now.
///
/// Windows has no path-based stat that reports the file index, so this opens the
/// path and asks the handle. That second open is itself resolved fresh, which is
/// exactly what the comparison needs.
#[cfg(windows)]
pub(crate) fn path_identity(path: &std::path::Path) -> std::io::Result<FileIdentity> {
    file_identity(&open_read_options().open(path)?)
}

/// How many directory entries name the object at `path` — its hard-link count.
///
/// Deliberately *not* folded into [`FileIdentity`]: "which object is this" and
/// "how many names does it have" are different questions, and a caller asking one
/// must not have to reason about the other. The one caller is `atomic_write`,
/// which uses `> 1` to mean "a rename here would detach this name from its
/// siblings, so write in place instead".
///
/// `path` is followed, so a symlink reports its target's count. Callers that care
/// about the difference must handle the symlink case *before* asking — which is
/// exactly the order `atomic_write` uses.
#[cfg(unix)]
pub(crate) fn hardlink_count(path: &std::path::Path) -> std::io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(std::fs::metadata(path)?.nlink())
}

/// How many directory entries name the object at `path` — its hard-link count.
///
/// Windows has hard links too (`CreateHardLinkW`, NTFS), and reports the count as
/// `nNumberOfLinks` in the same `BY_HANDLE_FILE_INFORMATION` that
/// [`file_identity`] reads. It is only available per *handle*, so unlike the unix
/// `stat` this has to open the path — which also means it can fail where the unix
/// version would not (a sharing violation, no read access), and a caller must
/// decide what an error means for it.
///
/// The open follows links, as on unix; see the unix twin for why that is the
/// caller's problem to sequence.
#[cfg(windows)]
pub(crate) fn hardlink_count(path: &std::path::Path) -> std::io::Result<u64> {
    let info = by_handle_info(&std::fs::File::open(path)?)?;
    Ok(u64::from(info.nNumberOfLinks))
}

/// Resolve lexical `..` and `.` path components so the returned `PathBuf`
/// contains no unprocessed parent-directory or current-directory components.
///
/// For absolute paths, `..` at the root is a no-op (cannot go above `/`).
/// For relative paths, a leading `..` is preserved because it refers to the
/// (unknown) working directory's parent.
fn normalize_path(path: &std::path::Path) -> PathBuf {
    use std::path::Component;
    let mut stack: Vec<Component> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => { /* skip */ }
            Component::ParentDir => {
                if let Some(Component::Normal(_)) = stack.last() {
                    stack.pop();
                } else if matches!(
                    stack.last(),
                    Some(Component::RootDir) | Some(Component::Prefix(_))
                ) {
                    // absolute path at root — `..` is a no-op
                } else {
                    // relative path with no normal component — preserve `..`
                    stack.push(Component::ParentDir);
                }
            }
            other => stack.push(other),
        }
    }
    let mut result = PathBuf::new();
    for component in &stack {
        match component {
            Component::RootDir => result.push("/"),
            Component::Prefix(p) => result.push(p.as_os_str()),
            Component::Normal(s) => result.push(s),
            Component::ParentDir => result.push(".."),
            Component::CurDir => result.push("."),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- open-handle identity guard ----

    /// The guard passes for an ordinary file: the handle and the path name the
    /// same object, so nothing is rejected on the happy path.
    #[test]
    fn guard_not_swapped_canon_accepts_an_unswapped_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "hello").unwrap();

        let file = std::fs::File::open(&path).unwrap();
        let canon = canonicalize_nearest(&path);
        assert!(guard_not_swapped_canon(&file, &canon, &path, true).is_ok());
    }

    /// The TOCTOU case the guard exists for: open resolves to one object, then
    /// the path is repointed at another before the check runs. The handle still
    /// holds the *original* — reading through it would hand back content the
    /// path-based secret guard never saw — so the identities disagree and the
    /// read is rejected. (On Windows the identity pair is the volume serial +
    /// file index, through `GetFileInformationByHandle`.)
    #[test]
    fn guard_not_swapped_canon_rejects_a_path_repointed_after_open() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("secret");
        let decoy = dir.path().join("decoy");
        std::fs::write(&secret, "TOKEN=sk-live").unwrap();
        std::fs::write(&decoy, "nothing to see").unwrap();

        // `link` points at the secret; open it and hold that handle.
        let link = dir.path().join("link");
        if !hrdr_test_support::symlink_or_skip(&secret, &link) {
            return;
        }
        let file = std::fs::File::open(&link).unwrap();

        // Now repoint it at the harmless file — the swap a path-based guard
        // would be fooled by.
        std::fs::remove_file(&link).unwrap();
        assert!(hrdr_test_support::symlink_or_skip(&decoy, &link));

        let canon = canonicalize_nearest(&link);
        let err = guard_not_swapped_canon(&file, &canon, &link, true)
            .expect_err("the swap must be caught");
        assert!(
            err.to_string()
                .contains("changed while it was being validated"),
            "{err}"
        );
    }

    /// A path that no longer resolves at all is also a failure, not a silent
    /// pass: the comparison cannot be made, so the read does not proceed.
    #[test]
    fn guard_not_swapped_canon_errors_when_the_path_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transient.txt");
        std::fs::write(&path, "x").unwrap();

        let file = std::fs::File::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let canon = canonicalize_nearest(&path);
        assert!(guard_not_swapped_canon(&file, &canon, &path, true).is_err());
    }

    /// The link count is 1 for a lone file and rises with each extra name — the
    /// only distinction `atomic_write` asks it to make. Read through `nlink` on
    /// unix and `GetFileInformationByHandle` on Windows.
    #[test]
    fn hardlink_count_sees_the_extra_name() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        std::fs::write(&a, "x").unwrap();
        assert_eq!(hardlink_count(&a).unwrap(), 1);

        let b = dir.path().join("b.txt");
        std::fs::hard_link(&a, &b).unwrap();
        assert_eq!(hardlink_count(&a).unwrap(), 2);
        assert_eq!(hardlink_count(&b).unwrap(), 2, "either name reports both");

        std::fs::remove_file(&b).unwrap();
        assert_eq!(hardlink_count(&a).unwrap(), 1);
    }

    #[test]
    fn a_leading_tilde_slash_resolves_under_the_home_directory() {
        let home = sandbox::home_dir().expect("the test environment sets a home");
        let base = std::path::Path::new("base");
        assert_eq!(resolve_under(base, "~/x/y"), home.join("x/y"));
    }

    #[test]
    fn a_lone_tilde_resolves_to_the_home_directory() {
        let home = sandbox::home_dir().expect("the test environment sets a home");
        assert_eq!(resolve_under(std::path::Path::new("base"), "~"), home);
    }

    #[test]
    fn a_tilde_that_is_not_a_leading_component_is_left_alone() {
        let base = std::path::Path::new("base");
        assert_eq!(resolve_under(base, "a/~/b"), base.join("a/~/b"));
        assert_eq!(resolve_under(base, "~user/x"), base.join("~user/x"));
        // A backslash is a file-name character on unix, not a separator.
        #[cfg(unix)]
        assert_eq!(resolve_under(base, "~\\x"), base.join("~\\x"));
    }

    // ---- canonicalize_nearest / normalize_path ----

    #[test]
    fn canonicalize_nearest_removes_dotdot_within_unresolved_suffix() {
        let dir = tempfile::tempdir().unwrap();
        // Canonicalize the temp root so both sides of the comparisons share the
        // real ancestor form: resolves the macOS `/var` → `/private/var` symlink
        // and matches the `\\?\` verbatim prefix `std::fs::canonicalize` adds on
        // Windows (`canonicalize_nearest` canonicalizes the existing ancestor). A
        // no-op on Linux.
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let cwd = root.join("project");
        std::fs::create_dir_all(&cwd).unwrap();

        // Path where the unresolved suffix contains `..` that would escape
        // above cwd: project/nonexistent/../../outside/file
        let path = cwd.join("nonexistent/../../outside/file");

        let canon = canonicalize_nearest(&path);
        // The normalized result must NOT start with cwd (the `../../..` escapes).
        assert!(
            !canon.starts_with(&cwd),
            "escaped path {canon:?} must not start with cwd {cwd:?}"
        );
        // The result should be inside the tempdir parent (one level above cwd).
        assert!(
            canon.starts_with(&root),
            "escaped path {canon:?} must resolve within the temp root {root:?}"
        );
    }

    #[test]
    fn canonicalize_nearest_preserves_legitimate_deep_paths() {
        let dir = tempfile::tempdir().unwrap();
        // Canonicalize the temp root first: on macOS it lives under a `/var` →
        // `/private/var` symlink, so `canonicalize_nearest` (which resolves the
        // real ancestors) would otherwise not start with the un-resolved path.
        // A no-op on Linux.
        let cwd = std::fs::canonicalize(dir.path()).unwrap().join("project");
        std::fs::create_dir_all(&cwd).unwrap();

        // A non-existing nested file inside cwd stays under cwd after normalization.
        let path = cwd.join("src/main.rs");
        let canon = canonicalize_nearest(&path);
        assert!(
            canon.starts_with(&cwd),
            "legitimate path {canon:?} must start with cwd {cwd:?}"
        );
    }

    #[test]
    fn canonicalize_nearest_resolves_dotdot_in_middle_of_nonexistent() {
        let dir = tempfile::tempdir().unwrap();
        // Canonical root so the expected path matches `canonicalize_nearest`'s
        // resolved ancestor on macOS (`/private`) and Windows (`\\?\`). No-op on
        // Linux.
        let cwd = std::fs::canonicalize(dir.path()).unwrap().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        // `sub` doesn't exist, but `../other` inside the unresolved suffix
        // should resolve to just `other` at cwd level.
        let path = cwd.join("sub/../other/file");
        let canon = canonicalize_nearest(&path);
        assert_eq!(canon, cwd.join("other/file"));
    }

    /// `..` below a symlinked directory resolves where the OS would put a write.
    /// With `project/link -> outside/deep`, `project/link/x/../../escaped` reads
    /// as `project/escaped`. Unix steps up from the resolved head, so once a
    /// write creates `x` it lands in `outside/escaped`: the guard has to see
    /// that, or the write leaves the project unnoticed. Windows steps up in the
    /// text, before following the link, so there it is `project/escaped`.
    /// Skips on a Windows machine that may not create symlinks (never on CI).
    #[test]
    fn normalize_path_handles_existing_and_nonexistent_symlink_targets() {
        let dir = tempfile::tempdir().unwrap();
        // Canonical root so the expected path matches `canonicalize_nearest`'s
        // resolved ancestor on macOS (`/private`) and Windows (`\\?\`).
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let cwd = root.join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let deep = root.join("outside/deep");
        std::fs::create_dir_all(&deep).unwrap();
        if !hrdr_test_support::symlink_or_skip(&deep, &cwd.join("link")) {
            return;
        }

        let canon = canonicalize_nearest(&cwd.join("link/absent/../../escaped/file"));
        #[cfg(unix)]
        let lands = root.join("outside");
        #[cfg(windows)]
        let lands = cwd.clone();
        assert_eq!(canon, lands.join("escaped").join("file"));
    }

    /// A dangling symlink must resolve to its target: a write through it lands
    /// at the target, so the confinement guard has to see the target, not the
    /// lexical link path inside the root. A relative target with `..` (the
    /// classic escape) is resolved against the link's parent. Skips on a
    /// Windows machine that may not create symlinks (never on CI).
    #[test]
    fn canonicalize_nearest_resolves_a_dangling_symlink_to_its_target() {
        let dir = tempfile::tempdir().unwrap();
        // Canonical root so the expected path matches `canonicalize_nearest`'s
        // resolved ancestor on macOS (`/private`) and Windows (`\\?\`). No-op
        // on Linux.
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let tmp = root.join("tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        // `tmp/link -> tmp/../outside.txt`: parent exists, target does not.
        let link = tmp.join("link");
        if !hrdr_test_support::symlink_or_skip(std::path::Path::new("../outside.txt"), &link) {
            return;
        }

        let canon = canonicalize_nearest(&link);
        assert!(
            canon.ends_with("outside.txt"),
            "resolved path {canon:?} must end in the target's name"
        );
        assert!(
            !canon.starts_with(&tmp),
            "resolved path {canon:?} must not stay under tmp {tmp:?}"
        );
    }

    /// A dangling symlink in the MIDDLE of the path resolves too: a path below
    /// it lies under the link's target, so `tmp/link/file` with
    /// `link -> ../outside` must not be reported under `tmp`.
    #[test]
    fn canonicalize_nearest_resolves_a_dangling_symlink_mid_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let tmp = root.join("tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        // `tmp/link -> tmp/../outside`, a directory that does not exist.
        let link = tmp.join("link");
        if !hrdr_test_support::symlink_or_skip(std::path::Path::new("../outside"), &link) {
            return;
        }

        let canon = canonicalize_nearest(&link.join("sub").join("file.txt"));
        assert_eq!(canon, root.join("outside").join("sub").join("file.txt"));
        assert!(
            !canon.starts_with(&tmp),
            "{canon:?} must not stay under {tmp:?}"
        );
    }

    /// A symlink loop must terminate — the hop budget caps the recursion —
    /// rather than hang forever. A write through the loop would fail with
    /// ELOOP anyway, so falling back to the lexical path is safe.
    #[test]
    fn canonicalize_nearest_terminates_on_a_symlink_loop() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("a");
        if !hrdr_test_support::symlink_or_skip(std::path::Path::new("a"), &link) {
            return;
        }

        // Returns *some* path — the point is it doesn't hang.
        let canon = canonicalize_nearest(&link);
        assert!(!canon.as_os_str().is_empty());
    }

    /// The plain spelling handed to a sub-agent uses `canonical_cwd`'s spelling
    /// when the folder exists, and falls back to the nearest resolved path when
    /// it is missing.
    #[test]
    fn canonical_cwd_or_nearest_resolves_existing_and_missing_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical_cwd(dir.path()).unwrap();
        let nested = root.join("nested");
        std::fs::create_dir(&nested).unwrap();
        assert_eq!(
            canonical_cwd_or_nearest(&nested),
            canonical_cwd(&nested).unwrap()
        );
        assert_eq!(
            canonical_cwd_or_nearest(&nested.join("missing/file")),
            canonicalize_nearest(&nested).join("missing/file")
        );
    }

    /// A device path or pipe share is returned untouched, and a symlink to one
    /// stays a device path instead of being opened or canonicalized.
    #[cfg(windows)]
    #[test]
    fn canonicalize_nearest_leaves_a_device_or_pipe_share_path_unopened() {
        for path in [
            r"\\.\pipe\hrdr-none",
            r"\\localhost\pipe\hrdr-none",
            r"\\?\UNC\localhost\pipe\hrdr-none",
        ] {
            let given = std::path::Path::new(path);
            assert_eq!(canonicalize_nearest(given), normalize_path(given));
        }
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("pipe-link");
        if hrdr_test_support::symlink_or_skip(
            std::path::Path::new(r"\\localhost\pipe\hrdr-none"),
            &link,
        ) {
            let resolved = canonicalize_nearest(&link);
            assert!(
                crate::file_read::is_windows_device_path(&resolved),
                "{resolved:?}"
            );
        }
    }

    /// The directory `/cwd` records is spelled the way a process started there
    /// reports its own cwd — how a relaunched or recovered session finds the
    /// session it was saved as.
    #[test]
    fn canonical_cwd_is_the_spelling_a_process_started_there_reports() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        let recorded = canonical_cwd(&nested).unwrap();

        let mut probe = if cfg!(windows) {
            let mut probe = std::process::Command::new("cmd");
            probe.args(["/d", "/c", "cd"]);
            probe
        } else {
            let mut probe = std::process::Command::new("sh");
            probe.args(["-c", "pwd -P"]);
            probe
        };
        let output = probe.current_dir(&recorded).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            recorded.to_string_lossy()
        );
    }
}
