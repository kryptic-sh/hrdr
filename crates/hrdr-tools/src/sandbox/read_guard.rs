//! Path-form read checks and symlink-safe resolution for `jail`.
//!
//! A jailed path is refused by its **form** before any filesystem call: on
//! Windows a UNC, device, verbatim-UNC or other verbatim prefix (except
//! `\\?\X:\` and `\\?\Volume{GUID}\`), a drive prefix without a root, or a colon
//! in any later component; on Unix an absolute path under `/net` or macOS's
//! `/System/Volumes/Data/net`. A prefix a readable root itself has is allowed (a
//! session folder on a share or under `/net`). The components are then walked
//! (in the verbatim form on Windows, after forward slashes become backslashes)
//! with each symlink target checked for form before it is followed, and the
//! result goes through `canonicalize_nearest`, `check_read` and the secret guard
//! on that canonical path.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{
    Component,
    Path,
    PathBuf,
};

use super::*;
use crate::paths::MAX_CANON_SYMLINKS;

fn is_sep(byte: u8) -> bool {
    byte == b'/' || byte == b'\\'
}

/// A path's raw bytes without a lossy text conversion (`OsStr::as_encoded_bytes`
/// is exact on every platform).
fn path_bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_encoded_bytes()
}

fn starts_with_ignore_ascii_case(hay: &[u8], needle: &[u8]) -> bool {
    hay.len() >= needle.len() && hay[..needle.len()].eq_ignore_ascii_case(needle)
}

/// Compare two path components for equality: case-folded when both are UTF-8
/// (Windows and macOS compare file names case-insensitively, and the crate uses
/// Unicode lowercasing so two spellings of one server, share or volume directory
/// fold equal), ASCII-case-insensitive raw bytes otherwise rather than lossy text.
fn eq_folded(a: &[u8], b: &[u8]) -> bool {
    match (std::str::from_utf8(a), std::str::from_utf8(b)) {
        (Ok(a), Ok(b)) => a.to_lowercase() == b.to_lowercase(),
        _ => a.eq_ignore_ascii_case(b),
    }
}

/// Split a UNC body (the part after `\\`, or after `\\?\UNC\`) into
/// `(server, share, tail-after-share)`. `None` when either name is empty.
fn split_unc(body: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    let mut i = 0;
    while i < body.len() && is_sep(body[i]) {
        i += 1;
    }
    let server_start = i;
    while i < body.len() && !is_sep(body[i]) {
        i += 1;
    }
    if i == server_start {
        return None;
    }
    let server = &body[server_start..i];
    while i < body.len() && is_sep(body[i]) {
        i += 1;
    }
    let share_start = i;
    while i < body.len() && !is_sep(body[i]) {
        i += 1;
    }
    if i == share_start {
        return None;
    }
    let share = &body[share_start..i];
    let tail = if i < body.len() {
        &body[i + 1..]
    } else {
        &body[i..]
    };
    Some((server, share, tail))
}

/// `(server, share)` of a UNC or verbatim-UNC prefix, for the readable-root
/// exception; `None` for a local drive or device/other prefix.
fn unc_prefix(path: &[u8]) -> Option<(&[u8], &[u8])> {
    if path.len() < 2 || !is_sep(path[0]) || !is_sep(path[1]) {
        return None;
    }
    let rest = &path[2..];
    if rest.len() >= 2 && rest[0] == b'?' && is_sep(rest[1]) {
        let after = &rest[2..];
        if after.len() >= 4 && starts_with_ignore_ascii_case(after, b"UNC") && is_sep(after[3]) {
            let (server, share, _) = split_unc(&after[4..])?;
            return Some((server, share));
        }
        return None;
    }
    if rest.first() == Some(&b'.') {
        return None;
    }
    let (server, share, _) = split_unc(rest)?;
    Some((server, share))
}

/// Whether any component after the root/prefix holds a colon: an alternate
/// data stream, or a drive spelled in the middle of the path.
fn later_component_has_colon(rest: &[u8]) -> bool {
    rest.split(|&b| is_sep(b))
        .filter(|p| !p.is_empty())
        .any(|p| p.contains(&b':'))
}

fn unc_allowed(server: &[u8], share: &[u8], roots: &[&[u8]]) -> bool {
    roots.iter().any(|root| {
        unc_prefix(root).is_some_and(|(root_server, root_share)| {
            eq_folded(server, root_server) && eq_folded(share, root_share)
        })
    })
}

/// What a local `\\?\` prefix names, parsed from the bytes after `\\?\`.
enum VerbatimTarget<'a> {
    Unc {
        server: &'a [u8],
        share: &'a [u8],
        tail: &'a [u8],
    },
    Drive {
        tail: &'a [u8],
    },
    Volume {
        tail: &'a [u8],
    },
}

/// Parse the bytes after a `\\?\` prefix: a local verbatim target (`UNC`,
/// drive root or volume GUID) or a device namespace such as `pipe\…`,
/// `PhysicalDrive0` or `GLOBALROOT\…`. Names compare without case.
fn verbatim_target(after: &[u8]) -> Option<VerbatimTarget<'_>> {
    if after.len() >= 4 && starts_with_ignore_ascii_case(after, b"UNC") && is_sep(after[3]) {
        let (server, share, tail) = split_unc(&after[4..])?;
        return Some(VerbatimTarget::Unc {
            server,
            share,
            tail,
        });
    }
    if after.len() >= 3 && after[0].is_ascii_alphabetic() && after[1] == b':' && is_sep(after[2]) {
        return Some(VerbatimTarget::Drive { tail: &after[3..] });
    }
    verbatim_volume_tail(after).map(|tail| VerbatimTarget::Volume { tail })
}

/// Whether the bytes after a `\\?\` prefix name a local verbatim target
/// (`X:\`, `UNC\server\share`, `Volume{GUID}`) rather than a device namespace
/// (`\\?\pipe\x`, `\\?\PhysicalDrive0`, `\\?\GLOBALROOT\Device\x`).
#[cfg(any(windows, test))]
pub(crate) fn verbatim_prefix_is_local(after: &[u8]) -> bool {
    verbatim_target(after).is_some()
}

/// The tail after a `\\?\Volume{GUID}\` prefix (a volume mounted on a folder),
/// or `None` when `after` (the bytes after `\\?\`) is not that local form.
fn verbatim_volume_tail(after: &[u8]) -> Option<&[u8]> {
    if !starts_with_ignore_ascii_case(after, b"Volume{") {
        return None;
    }
    let close = after[7..].iter().position(|&b| b == b'}')?;
    let guid = &after[7..7 + close];
    if guid.is_empty() || guid.iter().any(|&b| is_sep(b)) {
        return None;
    }
    let rest = &after[7 + close + 1..];
    if rest.is_empty() {
        Some(rest)
    } else if is_sep(rest[0]) {
        Some(&rest[1..])
    } else {
        None
    }
}

/// Windows form rules over raw path bytes: refuses UNC, device, verbatim-UNC
/// and other verbatim forms except `\\?\X:\` and `\\?\Volume{GUID}\`, a drive
/// prefix without a root, and a colon in any later component. A UNC/verbatim-UNC
/// path is allowed only when a readable root has that same `\\server\share`
/// prefix.
fn windows_form_ok(path: &[u8], roots: &[&[u8]]) -> bool {
    if path.len() >= 2 && is_sep(path[0]) && is_sep(path[1]) {
        let rest = &path[2..];
        if rest.len() >= 2 && rest[0] == b'?' && is_sep(rest[1]) {
            return match verbatim_target(&rest[2..]) {
                Some(VerbatimTarget::Unc {
                    server,
                    share,
                    tail,
                }) => !later_component_has_colon(tail) && unc_allowed(server, share, roots),
                Some(VerbatimTarget::Drive { tail } | VerbatimTarget::Volume { tail }) => {
                    !later_component_has_colon(tail)
                }
                None => false,
            };
        }
        if rest.len() >= 2 && rest[0] == b'.' && is_sep(rest[1]) {
            return false;
        }
        let Some((server, share, tail)) = split_unc(rest) else {
            return false;
        };
        return !later_component_has_colon(tail) && unc_allowed(server, share, roots);
    }
    if !path.is_empty() && is_sep(path[0]) {
        return !later_component_has_colon(&path[1..]);
    }
    if path.len() >= 2 && path[0].is_ascii_alphabetic() && path[1] == b':' {
        if path.len() >= 3 && is_sep(path[2]) {
            return !later_component_has_colon(&path[3..]);
        }
        return false;
    }
    !later_component_has_colon(path)
}

/// The volume a Windows path's prefix names as a `(first, second)` pair: a
/// drive letter gives `(letter, empty)` and a UNC prefix gives
/// `(server, share)`, with the verbatim and plain spellings of one volume
/// returning the same pair. `None` for a relative path and for every other
/// prefix — `Prefix::Verbatim` such as `\\?\Volume{GUID}\` and
/// `Prefix::DeviceNS` are left to `windows_form_ok`.
#[cfg(windows)]
fn windows_volume_prefix(path: &Path) -> Option<(Vec<u8>, Vec<u8>)> {
    use std::path::{
        Component,
        Prefix,
    };
    let Component::Prefix(prefix) = path.components().next()? else {
        return None;
    };
    match prefix.kind() {
        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => Some((vec![drive], Vec::new())),
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => Some((
            server.as_encoded_bytes().to_vec(),
            share.as_encoded_bytes().to_vec(),
        )),
        _ => None,
    }
}

/// Whether `target`'s volume matches some readable root's volume by prefix
/// spelling: a drive letter or UNC `(server, share)` pair must equal a root's,
/// compared case-insensitively. It compares prefix spellings only — a `subst`
/// or mapped-drive alias of a root's volume is not resolved — and a target
/// with no drive or UNC prefix (including `Prefix::Verbatim`, which
/// `windows_form_ok` already governs) passes here. Without alias resolution, a
/// path on a drive or UNC share that no readable root uses cannot be shown to
/// resolve under one by prefix comparison, so it is refused before the walk
/// looks anything up there.
#[cfg(windows)]
fn windows_volume_allowed(target: &Path, roots: &[&Path]) -> bool {
    let Some((t_server, t_share)) = windows_volume_prefix(target) else {
        return true;
    };
    roots.iter().any(|root| {
        windows_volume_prefix(root).is_some_and(|(r_server, r_share)| {
            eq_folded(&t_server, &r_server) && eq_folded(&t_share, &r_share)
        })
    })
}

/// The components from `net` onward when `comps` is a `/net` path or macOS's
/// `/System/Volumes/Data/net` spelling of it, else `None`.
fn net_path_components<'a>(comps: &'a [&'a [u8]]) -> Option<&'a [&'a [u8]]> {
    if comps.first().is_some_and(|c| eq_folded(c, b"net")) {
        return Some(comps);
    }
    if comps.len() >= 4
        && eq_folded(comps[0], b"System")
        && eq_folded(comps[1], b"Volumes")
        && eq_folded(comps[2], b"Data")
        && eq_folded(comps[3], b"net")
    {
        return Some(&comps[3..]);
    }
    None
}

/// Unix form rules: an absolute path under `/net` (automounted hosts) or its
/// macOS `/System/Volumes/Data/net` spelling is refused unless a readable root
/// is under the same `/net/<host>`. The comparison folds case: macOS filesystems
/// resolve `/NET` and `/net` to the same directory.
fn unix_form_ok(path: &[u8], roots: &[&[u8]]) -> bool {
    if !path.starts_with(b"/") {
        return true;
    }
    let comps: Vec<&[u8]> = path
        .split(|&b| b == b'/')
        .filter(|c| !c.is_empty())
        .collect();
    let Some(pcomps) = net_path_components(&comps) else {
        return true;
    };
    let key_len = pcomps.len().min(2);
    roots.iter().any(|root| {
        if !root.starts_with(b"/") {
            return false;
        }
        let rcomps: Vec<&[u8]> = root
            .split(|&b| b == b'/')
            .filter(|c| !c.is_empty())
            .collect();
        let Some(rcomps) = net_path_components(&rcomps) else {
            return false;
        };
        rcomps.len() >= key_len
            && rcomps[..key_len]
                .iter()
                .zip(&pcomps[..key_len])
                .all(|(a, b)| eq_folded(a, b))
    })
}

/// The pure lexical form check: `true` when `path`'s text alone is refused
/// under `roots`, classified by `windows` (Windows or Unix rules), never by the
/// host that happens to run the test.
pub(super) fn form_refused(path: &Path, roots: &[&Path], windows: bool) -> bool {
    let root_bytes: Vec<&[u8]> = roots.iter().map(|root| path_bytes(root)).collect();
    let bytes = path_bytes(path);
    if windows {
        !windows_form_ok(bytes, &root_bytes)
    } else {
        !unix_form_ok(bytes, &root_bytes)
    }
}

/// Split `path` into its root prefix (kept verbatim) and remaining components.
fn split_root(path: &Path) -> (PathBuf, VecDeque<OsString>) {
    let mut base = PathBuf::new();
    let mut queue = VecDeque::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => base.push(prefix.as_os_str()),
            Component::RootDir => base.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => queue.push_back(OsString::from("..")),
            Component::Normal(name) => queue.push_back(name.to_os_string()),
        }
    }
    (base, queue)
}

/// Collapse lexical `..` in Windows path text before any lookup, as Windows
/// itself does (and as `canonicalize_nearest_bounded` explains): `a\..\evil`
/// names `evil`, whether or not `a` is a link.
#[cfg(windows)]
fn collapse_windows_dotdot(path: &Path) -> PathBuf {
    let mut stack: Vec<Component> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(stack.last(), Some(Component::Normal(_))) {
                    stack.pop();
                } else if !matches!(
                    stack.first(),
                    Some(Component::Prefix(_)) | Some(Component::RootDir)
                ) {
                    stack.push(Component::ParentDir);
                }
            }
            other => stack.push(other),
        }
    }
    let mut out = PathBuf::new();
    for component in stack {
        out.push(component.as_os_str());
    }
    out
}

/// Every `/` in Windows path text turned into `\`: Windows accepts both as
/// separators, but the verbatim rewrite and the `..` collapse treat only `\`
/// as one.
#[cfg(any(windows, test))]
fn windows_backslashes(path: &Path) -> PathBuf {
    let bytes = path_bytes(path);
    if !bytes.contains(&b'/') {
        return path.to_path_buf();
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{
            OsStrExt,
            OsStringExt,
        };
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .map(|c| {
                if c == u16::from(b'/') {
                    u16::from(b'\\')
                } else {
                    c
                }
            })
            .collect();
        PathBuf::from(OsString::from_wide(&wide))
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let converted: Vec<u8> = bytes
            .iter()
            .map(|&b| if b == b'/' { b'\\' } else { b })
            .collect();
        PathBuf::from(OsString::from_vec(converted))
    }
    #[cfg(not(any(unix, windows)))]
    {
        path.to_path_buf()
    }
}

/// How [`windows_verbatim`] rewrites raw path bytes: the prefix to prepend and
/// how many leading bytes are replaced; `None` leaves the path as written.
#[cfg(any(windows, test))]
fn windows_verbatim_rewrite(bytes: &[u8]) -> Option<(&'static str, usize)> {
    if bytes.len() >= 2 && is_sep(bytes[0]) && is_sep(bytes[1]) {
        if bytes.len() >= 4 && (bytes[2] == b'?' || bytes[2] == b'.') && is_sep(bytes[3]) {
            return None;
        }
        return Some((r"\\?\UNC\", 2));
    }
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Some((r"\\?\", 0));
    }
    None
}

/// A Windows path in its verbatim spelling: `C:\x` becomes `\\?\C:\x` and
/// `\\server\share\x` becomes `\\?\UNC\server\share\x`, while a path already
/// verbatim or with no drive/UNC prefix is left as written. Windows parses the
/// verbatim form literally — no device names, trailing dots or spaces — so the
/// walk looks at exactly the name it checked.
#[cfg(any(windows, test))]
fn windows_verbatim(path: &Path) -> PathBuf {
    let Some((prefix, skip)) = windows_verbatim_rewrite(path_bytes(path)) else {
        return path.to_path_buf();
    };
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{
            OsStrExt,
            OsStringExt,
        };
        let mut wide: Vec<u16> = prefix.encode_utf16().collect();
        wide.extend(path.as_os_str().encode_wide().skip(skip));
        PathBuf::from(OsString::from_wide(&wide))
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let mut raw = prefix.as_bytes().to_vec();
        raw.extend_from_slice(&path_bytes(path)[skip..]);
        PathBuf::from(OsString::from_vec(raw))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (prefix, skip);
        path.to_path_buf()
    }
}

/// A path refused by the sandbox's lexical form rules, with the same message a
/// root refusal carries. Keeping the type lets a caller tell a form refusal from
/// a root refusal (a relative `@alice:hello` is prose, not an existing file).
#[derive(Debug)]
pub(crate) struct ReadFormRefusal(pub(crate) String);

impl std::fmt::Display for ReadFormRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ReadFormRefusal {}

/// Whether `err` is a sandbox form refusal — the path's own form, checked
/// before any filesystem call, or a link target's form checked before the link
/// is followed.
pub fn is_read_form_refusal(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ReadFormRefusal>().is_some()
}

fn refuse_read(policy: &SandboxPolicy, shown: &Path, unix_style_paths: bool) -> anyhow::Error {
    anyhow::Error::new(ReadFormRefusal(format!(
        "sandbox: refusing to read {} — this agent is strictly confined and may read only \
         under: {}.",
        crate::display_path(shown, unix_style_paths),
        join_paths(&policy.readable_roots, unix_style_paths)
    )))
}

impl SandboxPolicy {
    /// Resolve `path` for a read under this policy. In jail the path's form and
    /// every symlink target's form are checked before anything is followed, and
    /// the result is canonicalized (long names, real case, resolved links). The
    /// caller runs `check_read` and the secret guard on the returned canonical
    /// path, and opens or walks that path rather than the typed one.
    pub(crate) fn canonicalize_read(
        &self,
        path: &Path,
        cwd: &Path,
        unix_style_paths: bool,
    ) -> anyhow::Result<PathBuf> {
        if self.mode != SandboxMode::Jail {
            return Ok(canonicalize_nearest(path));
        }
        let mut roots: Vec<&Path> = self.readable_roots.iter().map(PathBuf::as_path).collect();
        roots.push(cwd);
        let windows = cfg!(windows);
        if form_refused(path, &roots, windows) {
            return Err(refuse_read(self, path, unix_style_paths));
        }
        #[cfg(windows)]
        if !windows_volume_allowed(path, &roots) {
            return Err(refuse_read(self, path, unix_style_paths));
        }
        #[cfg(windows)]
        let resolved = {
            let backslashes = windows_backslashes(path);
            let collapsed = collapse_windows_dotdot(&backslashes);
            let verbatim = windows_verbatim(&collapsed);
            self.walk_read_path(&verbatim, path, &roots, unix_style_paths)?
        };
        #[cfg(not(windows))]
        let resolved = self.walk_read_path(path, path, &roots, unix_style_paths)?;
        Ok(canonicalize_nearest(&resolved))
    }

    fn walk_read_path(
        &self,
        path: &Path,
        shown: &Path,
        roots: &[&Path],
        unix_style_paths: bool,
    ) -> anyhow::Result<PathBuf> {
        let windows = cfg!(windows);
        let (mut base, mut queue) = split_root(path);
        let mut hops = 0usize;
        while let Some(name) = queue.pop_front() {
            if name == "." {
                continue;
            }
            if name == ".." {
                base.pop();
                continue;
            }
            let candidate = base.join(&name);
            if form_refused(&candidate, roots, windows) {
                return Err(refuse_read(self, shown, unix_style_paths));
            }
            match std::fs::symlink_metadata(&candidate) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    hops += 1;
                    if hops > MAX_CANON_SYMLINKS {
                        return Err(anyhow::anyhow!(
                            "can't resolve {}: too many levels of symbolic links",
                            crate::display_path(shown, unix_style_paths)
                        ));
                    }
                    let target = std::fs::read_link(&candidate).map_err(|e| {
                        anyhow::anyhow!(
                            "can't resolve {}: {e}",
                            crate::display_path(shown, unix_style_paths)
                        )
                    })?;
                    // A link target is checked for form before it is followed,
                    // including a Windows UNC/device/drive spelling on a host
                    // whose rules apply to it.
                    if form_refused(&target, roots, windows) {
                        return Err(refuse_read(self, shown, unix_style_paths));
                    }
                    let target_abs = if target.is_absolute() {
                        target.clone()
                    } else {
                        candidate
                            .parent()
                            .unwrap_or_else(|| Path::new("."))
                            .join(&target)
                    };
                    if form_refused(&target_abs, roots, windows) {
                        return Err(refuse_read(self, shown, unix_style_paths));
                    }
                    #[cfg(windows)]
                    {
                        if !windows_volume_allowed(&target_abs, roots) {
                            return Err(refuse_read(self, shown, unix_style_paths));
                        }
                    }
                    #[cfg(windows)]
                    let (new_base, target_queue) = {
                        let backslashes = windows_backslashes(&target_abs);
                        let collapsed = collapse_windows_dotdot(&backslashes);
                        let verbatim = windows_verbatim(&collapsed);
                        let (tb, tq) = split_root(&verbatim);
                        (Some(tb), tq)
                    };
                    #[cfg(not(windows))]
                    let (new_base, target_queue) = {
                        let (tb, tq) = split_root(&target);
                        if target.is_absolute() {
                            (Some(tb), tq)
                        } else {
                            (None, tq)
                        }
                    };
                    if let Some(new_base) = new_base {
                        base = new_base;
                    }
                    let mut next_queue = target_queue;
                    next_queue.append(&mut queue);
                    queue = next_queue;
                }
                Ok(_) | Err(_) => base.push(&name),
            }
        }
        Ok(base)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folded_comparison_is_case_folded_utf8_and_ascii_case_insensitive_bytes_otherwise() {
        assert!(eq_folded(b"Server", b"server"));
        assert!(eq_folded("Ünïcode".as_bytes(), "ünïcode".as_bytes()));
        assert!(eq_folded(&[b'a', 0xff], &[b'a', 0xff]));
        assert!(eq_folded(&[b'A', 0xff], &[b'a', 0xff]));
        assert!(!eq_folded(&[b'a', 0xff], &[b'a', 0xfe]));
        assert!(!eq_folded(&[b'a', 0xff], b"A"));
    }

    #[test]
    fn windows_form_rules_refuse_unc_device_drive_relative_and_colon_forms() {
        let root = Path::new(r"C:\allowed");
        let roots = [root];
        for path in [
            r"\\host\share\x",
            "//host/share/x",
            r"\\.\pipe\name",
            "//./C:/device",
            r"\\?\UNC\host\share\x",
            r"\\?\unc\host\share\x",
            r"\\?\C:relative",
            r"Z:foo",
            r"Z:",
            r"sub\Z:foo",
            r"file:stream",
            r"C:\allowed\file:stream",
            r"\\?\C:\allowed\file:stream",
        ] {
            assert!(
                form_refused(Path::new(path), &roots, true),
                "{path} must be refused by Windows form rules"
            );
        }
    }

    #[test]
    fn windows_form_rules_allow_ordinary_drive_paths_and_a_shared_unc_root() {
        let root = Path::new(r"C:\allowed");
        let roots = [root];
        for path in [
            r"C:\allowed\file",
            r"c:\ALLOWED\nested\file",
            r"\\?\C:\allowed\file",
            r"\\?\Volume{1234}\file",
            r"\\?\Volume{1234}\",
            r"\allowed\file",
            r"relative.txt",
        ] {
            assert!(
                !form_refused(Path::new(path), &roots, true),
                "{path} must be allowed by form"
            );
        }

        let share_root = Path::new(r"\\?\UNC\server\share\project");
        let share_roots = [share_root];
        for path in [
            r"\\server\share\project\file",
            r"\\?\UNC\server\share\project\file",
            r"//SERVER/Share/project/file",
        ] {
            assert!(
                !form_refused(Path::new(path), &share_roots, true),
                "{path} shares its UNC prefix with a readable root"
            );
        }
        let folded_roots = [Path::new(r"\\Ünïcode\Shäre\project")];
        for path in [
            r"\\ünïcode\shäre\project\file",
            r"\\?\UNC\Ünïcode\Shäre\project\file",
        ] {
            assert!(
                !form_refused(Path::new(path), &folded_roots, true),
                "{path} names the same share in another case"
            );
        }
        for path in [
            r"\\other\share\project\file",
            r"\\server\other\project\file",
            r"\\?\UNC\other\share\project\file",
        ] {
            assert!(
                form_refused(Path::new(path), &share_roots, true),
                "{path} is a UNC path no readable root has"
            );
        }
    }

    #[test]
    fn windows_verbatim_paths_are_rewritten_after_form_and_dotdot() {
        for (input, expected) in [
            (r"C:\allowed\NUL", r"\\?\C:\allowed\NUL"),
            (r"C:\allowed\file.", r"\\?\C:\allowed\file."),
            (
                r"\\server\share\project\file",
                r"\\?\UNC\server\share\project\file",
            ),
            (
                "//server/share/project/file",
                r"\\?\UNC\server\share\project\file",
            ),
            (
                "//?/UNC/server/share/project/file",
                r"\\?\UNC\server\share\project\file",
            ),
            ("//?/C:/x", r"\\?\C:\x"),
            (r"\\?\C:\allowed\file", r"\\?\C:\allowed\file"),
            (r"\\?\UNC\server\share\file", r"\\?\UNC\server\share\file"),
            (r"\\?\Volume{1234}\file", r"\\?\Volume{1234}\file"),
            (r"relative\file", r"relative\file"),
            (r"\rooted\file", r"\rooted\file"),
        ] {
            assert_eq!(
                windows_verbatim(&windows_backslashes(Path::new(input))),
                Path::new(expected),
                "{input}"
            );
        }
    }

    #[test]
    fn unix_form_rules_refuse_only_net_unless_a_root_is_under_it() {
        let root = Path::new("/srv/project");
        let roots = [root];
        for path in [
            "/net/host/share/file",
            "/net/host",
            "/net",
            "/NET/host/share/file",
            "/System/Volumes/Data/net/host/share/file",
            "/srv/project/file",
            "/tmp/file",
            "relative.txt",
        ] {
            let expect =
                path.split('/').any(|c| c.eq_ignore_ascii_case("net")) && !path.starts_with("/srv");
            assert_eq!(
                form_refused(Path::new(path), &roots, false),
                expect,
                "{path}"
            );
        }

        let net_root = Path::new("/net/host/share/project");
        let net_roots = [net_root];
        assert!(!form_refused(
            Path::new("/net/host/share/project/file"),
            &net_roots,
            false
        ));
        assert!(!form_refused(
            Path::new("/System/Volumes/Data/net/host/share/project/file"),
            &net_roots,
            false
        ));
        assert!(!form_refused(
            Path::new("/NET/HOST/share/project/file"),
            &net_roots,
            false
        ));
        assert!(form_refused(
            Path::new("/net/other/share/project/file"),
            &net_roots,
            false
        ));
    }

    /// On Unix a Windows-looking name is just a name: backslash and colon are
    /// file-name characters, so the same input the Windows rules refuse passes
    /// the Unix form check.
    #[test]
    fn unix_form_rules_treat_windows_looking_names_as_plain_names() {
        let root = Path::new("/srv/project");
        let roots = [root];
        for path in [
            r"\\host\share\x",
            r"\\.\pipe\name",
            r"\\?\UNC\host\share\x",
            r"Z:foo",
            r"sub\Z:foo",
            r"file:stream",
            r"\\?\Volume{1234}\file",
        ] {
            assert!(
                !form_refused(Path::new(path), &roots, false),
                "{path} is an ordinary Unix name"
            );
        }
    }

    #[test]
    fn a_jailed_symlink_target_is_checked_before_it_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("inside.txt"), "inside").unwrap();
        let outside_file = outside.join("outside.txt");
        std::fs::write(&outside_file, "outside").unwrap();
        let policy = SandboxPolicy {
            mode: SandboxMode::Jail,
            writable_roots: Vec::new(),
            dropped_default_roots: Vec::new(),
            readable_roots: vec![crate::canonicalize_nearest(&root)],
            cache_roots: Vec::new(),
            wrap_tool_results: false,
        };

        let link_out = root.join("link-out");
        if hrdr_test_support::symlink_or_skip(&outside_file, &link_out) {
            let canon = policy.canonicalize_read(&link_out, &root, true).unwrap();
            assert!(
                policy.check_read(&canon, &link_out, true).is_err(),
                "a link target outside the readable roots must be refused"
            );
        }
        let link_in = root.join("link-in");
        if hrdr_test_support::symlink_or_skip(Path::new("inside.txt"), &link_in) {
            let canon = policy.canonicalize_read(&link_in, &root, true).unwrap();
            assert!(
                policy.check_read(&canon, &link_in, true).is_ok(),
                "a link target inside the root is allowed"
            );
            assert!(canon.ends_with("inside.txt"), "{canon:?}");
        }
        #[cfg(unix)]
        {
            let link_net = root.join("link-net");
            if hrdr_test_support::symlink_or_skip(Path::new("/net/host/x"), &link_net) {
                let err = policy
                    .canonicalize_read(&link_net, &root, true)
                    .expect_err("an automount target is refused before it is looked up");
                assert!(
                    err.to_string().contains("sandbox: refusing to read"),
                    "{err}"
                );
            }
        }
        #[cfg(windows)]
        {
            let link_drive = root.join("link-drive");
            if hrdr_test_support::symlink_or_skip(Path::new(r"Z:foo"), &link_drive) {
                assert!(
                    policy.canonicalize_read(&link_drive, &root, true).is_err(),
                    "a link to a drive-relative path is refused before it is followed"
                );
            }
            let link_unc = root.join("link-unc");
            if hrdr_test_support::symlink_or_skip(Path::new(r"\\foo"), &link_unc) {
                assert!(
                    policy.canonicalize_read(&link_unc, &root, true).is_err(),
                    "a link to a UNC target without a share is refused before it is followed"
                );
            }
            let link_rooted = root.join("link-rooted");
            if hrdr_test_support::symlink_or_skip(Path::new(r"\foo"), &link_rooted) {
                let err = crate::open_read_file(&policy, &root, "link-rooted", true)
                    .expect_err("a rooted target outside the folder is refused");
                assert!(
                    err.to_string().contains("sandbox: refusing to read"),
                    "a link to a rooted path is refused after resolution: {err}"
                );
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_off_volume_paths_and_links_are_refused_before_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let policy = SandboxPolicy {
            mode: SandboxMode::Jail,
            writable_roots: Vec::new(),
            dropped_default_roots: Vec::new(),
            readable_roots: vec![crate::canonicalize_nearest(&root)],
            cache_roots: Vec::new(),
            wrap_tool_results: false,
        };
        let own_drive = std::env::temp_dir()
            .components()
            .next()
            .and_then(|c| match c {
                std::path::Component::Prefix(p) => match p.kind() {
                    std::path::Prefix::Disk(d) | std::path::Prefix::VerbatimDisk(d) => Some(d),
                    _ => None,
                },
                _ => None,
            });
        let other = if own_drive == Some(b'Z') { b'Y' } else { b'Z' };
        let off_volume = PathBuf::from(format!("{}:\\foo", other as char));
        assert!(
            policy.canonicalize_read(&off_volume, &root, true).is_err(),
            "a typed off-volume path is refused before it is looked up"
        );
        let link_off = root.join("link-off");
        if hrdr_test_support::symlink_or_skip(&off_volume, &link_off) {
            assert!(
                policy.canonicalize_read(&link_off, &root, true).is_err(),
                "a link to an off-volume target is refused before it is looked up"
            );
        }
    }
}
