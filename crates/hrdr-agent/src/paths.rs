//! Path helpers shared across hrdr's on-disk state (sessions, per-project
//! memory): all of them partition by working directory using the same folder
//! rule — [`cwd_slug`] for the name and [`project_dir`] for the folder, marker
//! check, collision suffix and legacy adoption — so they must agree on how it's
//! computed. Plus the one display helper — [`display_dir`] — that both the
//! agent (command sources) and the frontends (chrome, pickers) render paths
//! with, so they never disagree about where a `~` goes. Also [`in_git_repo`],
//! whether a working directory is inside a git repo.

use std::borrow::Cow;
use std::io;
use std::path::{
    Path,
    PathBuf,
};

/// The older flattening rule behind the pre-2026-12-21 project-folder key and
/// the sub-agent transcript ids: trim, keep only alphanumerics (everything else
/// becomes `-`), collapse runs of separators, and lowercase. It no longer names
/// a project folder ([`cwd_slug`] replaced it), but legacy adoption still has
/// to recognise folders created under it, and sub-agent transcript ids
/// (`delegation::child_transcript`) still use it.
pub(crate) fn flatten_slug(s: &str) -> String {
    s.trim()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase()
}

/// Name of the marker file a project folder carries: its content is the
/// normalized cwd ([`normalize_cwd`]) the folder belongs to. A dotfile with no
/// extension of its own, so nothing that lists memory files (`*.md`), session
/// files (`*.json`) or sweeps retention ever reads it as data. The name is
/// defined once, in `hrdr-tools`, so the memory tools that write it and these
/// path helpers that read it cannot disagree.
pub(crate) use hrdr_tools::CWD_MARKER_FILE;

/// Slug for a working directory — the per-cwd subdirectory name. The cwd with
/// its path separators (`/`, and `\` in the `windows` style) and the characters
/// Windows rejects (`< > : " | ? *`) replaced by `-`; `_`, `.` and case kept on
/// Unix, the whole path lowercased first in the `windows` style
/// ([`normalize_cwd`]). So `/home/me/Projects/foo` → `-home-me-Projects-foo`.
/// Trailing dots and spaces are dropped (Windows rejects or silently strips
/// them), a name Windows reserves as a device (`CON`, `NUL`, …) gets a trailing
/// `-`, and an empty cwd, root `/`, or an all-dots entry (`.` or `..`, which
/// would escape the folder) → `root`.
///
/// No hash suffix in the ordinary case. A slug longer than
/// `CWD_SLUG_MAX_BYTES` is cut to fit beside `-` and
/// `CWD_SLUG_HASH_HEX_CHARS` hex digits of the SHA-256 of the normalized path.
/// The folder resolver (`paths::project_dir`) adds that suffix too when the
/// plain slug already names a folder belonging to a different cwd (see
/// [`CWD_MARKER_FILE`]). SHA-256 rather than `std`'s `DefaultHasher`, whose
/// algorithm is unspecified and may change between Rust releases: the suffix
/// names folders on disk, so it has to stay the same across toolchains.
pub fn cwd_slug(cwd: &str) -> String {
    cwd_slug_with(cwd, cfg!(windows))
}

/// [`cwd_slug`] for a cwd spelled in another platform's style: `windows`
/// selects the Windows folding (lowercase, `\` a separator) rather than taking
/// this machine's style. A hub computing a slug for a cwd that belongs to
/// another node passes that node's style.
pub fn cwd_slug_with(cwd: &str, windows: bool) -> String {
    let normalized = normalize_cwd(cwd, windows);
    let plain = plain_slug_of_normalized(&normalized, windows);
    if plain.len() <= CWD_SLUG_MAX_BYTES {
        plain
    } else {
        hashed_slug_of(&plain, &normalized)
    }
}

/// The plain, unhashed slug for `cwd` — the folder name before any length or
/// collision suffix. Tests use it to assert the cap and collision rules.
#[cfg(test)]
pub(crate) fn plain_cwd_slug_with(cwd: &str, windows: bool) -> String {
    let normalized = normalize_cwd(cwd, windows);
    plain_slug_of_normalized(&normalized, windows)
}

/// Hex digits of the cwd's SHA-256 kept in the suffix a length-capped or
/// colliding folder name carries: as wide as the `u64` hash it replaced, and
/// plenty to keep apart the few paths on one machine that fold to the same
/// readable prefix.
pub(crate) const CWD_SLUG_HASH_HEX_CHARS: usize = 16;

/// Longest per-cwd slug, in bytes — the folder name [`cwd_slug`] makes under
/// the sessions root and the project-memory directory. The filesystem allows
/// `NAME_MAX` (255) bytes per component, and a Windows path has its own total
/// length limit; this stays well under both and counts bytes, not characters,
/// since that is what the filesystem caps.
pub(crate) const CWD_SLUG_MAX_BYTES: usize = 120;

// `readable_prefix` subtracts the suffix and its dash from the cap, so the
// cap has to leave room for them.
const _: () = assert!(CWD_SLUG_MAX_BYTES > CWD_SLUG_HASH_HEX_CHARS + 1);

/// The plain folder name for a normalized cwd: separators and the characters
/// Windows rejects become `-`, everything else is kept as written, then a
/// single portable path component is enforced — no trailing dots or spaces
/// (Windows strips them, so two names would collide on disk), no Windows
/// reserved device name (a `-` joins its base name, so it is no longer one),
/// and no `.`/`..` (which would resolve to the root or its parent instead of a
/// child folder). A cwd with no readable character of its own (empty, `/`,
/// `...`) becomes `root`.
fn plain_slug_of_normalized(normalized: &str, windows: bool) -> String {
    let mut out = String::with_capacity(normalized.len());
    for c in normalized.chars() {
        let replace = c == '/'
            || (windows && c == '\\')
            || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*');
        out.push(if replace { '-' } else { c });
    }
    while out.ends_with('.') || out.ends_with(' ') {
        out.pop();
    }
    if out.chars().all(|c| c == '-') {
        return "root".to_string();
    }
    if hrdr_tools::is_windows_device_name(&out) {
        // Add the dash inside the base name: `con` → `con-`, `con.txt` →
        // `con-.txt`, since `con.txt-` still has `con` as its base.
        match out.find('.') {
            Some(dot) => out.insert(dot, '-'),
            None => out.push('-'),
        }
    }
    out
}

/// The first [`CWD_SLUG_HASH_HEX_CHARS`] hex digits of the SHA-256 of a
/// normalized cwd.
fn sha_prefix(normalized: &str) -> String {
    let digest = hrdr_llm::sha256_hex(normalized.as_bytes());
    digest[..CWD_SLUG_HASH_HEX_CHARS].to_string()
}

/// `<readable>-<hash prefix>`: the readable part cut to fit beside the suffix
/// on a character boundary, without a trailing dash. The suffix hashes the full
/// path, so two long cwds sharing the prefix still get distinct names.
fn hashed_slug_of(plain: &str, normalized: &str) -> String {
    format!("{}-{}", readable_prefix(plain), sha_prefix(normalized))
}

/// The readable part of a hashed slug: `s` whole when it fits
/// [`CWD_SLUG_MAX_BYTES`] beside the `-<hash>` suffix, else as much of it as
/// fits, cut on a character boundary and stripped of a trailing dash.
fn readable_prefix(s: &str) -> &str {
    let room = CWD_SLUG_MAX_BYTES - CWD_SLUG_HASH_HEX_CHARS - 1;
    if s.len() <= room {
        return s;
    }
    let end = s
        .char_indices()
        .map(|(i, c)| i + c.len_utf8())
        .take_while(|&end| end <= room)
        .last()
        .unwrap_or(0);
    s[..end].trim_end_matches('-')
}

/// The form of `cwd` that identifies it: [`cwd_slug`] folds path separators and
/// Windows-rejected characters to `-`, so two different cwds can share a slug
/// (`/a/b-c` and `/a/b/c` both give `-a-b-c`); comparing the normalized path
/// itself is what tells them apart. On Windows (`windows`) the whole path is
/// lowercased: NTFS and FAT compare names case-insensitively by default, and
/// the working directory keeps whatever case the shell was given (the drive
/// letter at least, and every component in shells that don't correct it), so
/// one directory would otherwise key to a folder per spelling. Elsewhere the
/// path is used as is, since a case-sensitive filesystem can hold two
/// directories that differ only in case. A parameter rather than a
/// `cfg!(windows)` inside, so both sides are tested on every platform.
pub fn normalize_cwd(cwd: &str, windows: bool) -> Cow<'_, str> {
    if windows {
        Cow::Owned(cwd.to_lowercase())
    } else {
        Cow::Borrowed(cwd)
    }
}

// ── per-cwd folder resolution: marker, collision suffix, legacy adoption ──────

/// Where a cwd's folder resolves to under a data root (a sessions root or the
/// project-memory root), plus any old-scheme sibling folders resolution found
/// but left in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectDir {
    /// The folder for the cwd. A lookup may return a path that does not exist
    /// yet; the caller creating the folder claims it with
    /// [`claim_project_dir_with`].
    pub path: PathBuf,
    /// The folder's name (a single path component).
    pub slug: String,
    /// Old-scheme sibling folders (`<old-flatten>-<16 hex>`) left where they
    /// are — several that could not be told apart, or a move that failed. Empty
    /// in the ordinary case.
    pub legacy: Vec<PathBuf>,
}

/// Resolve `cwd`'s folder under `root` without creating the folder: a plain
/// folder carrying this cwd's marker (or no marker yet) is used, one carrying
/// another cwd's marker resolves to the hash-suffixed name, and an old-scheme
/// folder for the cwd is adopted (moved or merged) when the destination does
/// not exist yet. This machine's platform style.
pub(crate) fn project_dir(root: &Path, cwd: &str) -> ProjectDir {
    project_dir_with(root, cwd, cfg!(windows))
}

/// [`project_dir`] with an explicit platform style for the cwd.
pub(crate) fn project_dir_with(root: &Path, cwd: &str, windows: bool) -> ProjectDir {
    resolve_project_dir(root, cwd, windows)
}

/// The folder path for `cwd` without adopting, claiming or creating anything —
/// for a pure lookup like "is this session file in its cwd's folder?". A plain
/// folder that already exists (marker or not) is the answer; one belonging to
/// another cwd resolves to the hash-suffixed name.
pub(crate) fn project_dir_path_with(root: &Path, cwd: &str, windows: bool) -> PathBuf {
    let normalized = normalize_cwd(cwd, windows);
    let plain = plain_slug_of_normalized(&normalized, windows);
    if plain.len() > CWD_SLUG_MAX_BYTES {
        return root.join(hashed_slug_of(&plain, &normalized));
    }
    let plain_path = root.join(&plain);
    match marker_state(&plain_path, &normalized) {
        MarkerState::Other => root.join(hashed_slug_of(&plain, &normalized)),
        MarkerState::Mine | MarkerState::Missing => plain_path,
    }
}

fn resolve_project_dir(root: &Path, cwd: &str, windows: bool) -> ProjectDir {
    let normalized = normalize_cwd(cwd, windows);
    let normalized = normalized.as_ref();
    let plain_slug = plain_slug_of_normalized(normalized, windows);
    let hashed_slug = hashed_slug_of(&plain_slug, normalized);
    // A plain slug over the cap, or one whose folder carries another cwd's
    // marker, takes the hash-suffixed name. The hashed folder's marker is
    // written like any other but NOT checked here: a different cwd there would
    // be a SHA-256 prefix collision, which is not handled — the name stays the
    // best answer there is.
    let slug = if plain_slug.len() > CWD_SLUG_MAX_BYTES {
        hashed_slug.clone()
    } else {
        match marker_state(&root.join(&plain_slug), normalized) {
            MarkerState::Other => hashed_slug.clone(),
            MarkerState::Mine | MarkerState::Missing => plain_slug.clone(),
        }
    };
    let dest = root.join(&slug);
    let dest_exists = dest.is_dir();

    let candidates = legacy_candidates(root, normalized, &plain_slug, &slug);
    let (adopt, mut legacy) = select_legacy(&candidates, normalized, dest_exists);
    if !adopt.is_empty() {
        match adopt_legacy_folders(&dest, &adopt, normalized) {
            Ok(leftover) => legacy.extend(leftover),
            Err(_) => legacy.extend(adopt),
        }
    }
    legacy.sort();

    ProjectDir {
        path: dest,
        slug,
        legacy,
    }
}

/// Create `dir` and claim it for `normalized` (see
/// [`hrdr_tools::claim_cwd_marker`]), re-resolving to the hash-suffixed sibling
/// when a concurrent claimer took the plain folder between resolution and the
/// marker write.
pub(crate) fn claim_project_dir_with(
    root: &Path,
    cwd: &str,
    windows: bool,
) -> io::Result<ProjectDir> {
    let normalized = normalize_cwd(cwd, windows);
    let normalized = normalized.as_ref();
    for _ in 0..2 {
        let resolved = resolve_project_dir(root, cwd, windows);
        if hrdr_tools::claim_cwd_marker(&resolved.path, normalized)?
            == hrdr_tools::MarkerClaim::Claimed
        {
            return Ok(resolved);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "{} already belongs to another cwd",
            root.join(plain_slug_of_normalized(normalized, windows))
                .display()
        ),
    ))
}

/// What a folder's `cwd` marker says about the cwd being resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkerState {
    /// The marker names this cwd.
    Mine,
    /// The folder exists and its marker names another cwd.
    Other,
    /// No folder, no marker yet, or an empty marker an interrupted write left:
    /// unclaimed, so this cwd may claim (or repair) it.
    Missing,
}

fn marker_state(dir: &Path, normalized: &str) -> MarkerState {
    match std::fs::metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        // A plain file where the folder would go is not a folder belonging to
        // another cwd: leave the name as it is, and the create fails loudly.
        Ok(_) => return MarkerState::Missing,
        Err(_) => return MarkerState::Missing,
    }
    match std::fs::read_to_string(dir.join(CWD_MARKER_FILE)) {
        Ok(content) if content == normalized => MarkerState::Mine,
        Ok(content) if content.trim().is_empty() => MarkerState::Missing,
        Ok(_) => MarkerState::Other,
        Err(_) => MarkerState::Missing,
    }
}

/// The old-scheme readable prefix for a normalized cwd (`flatten_slug`, or
/// `root` for a cwd with no alphanumeric characters — the old slug's name).
pub(crate) fn old_flatten_prefix(normalized: &str) -> String {
    let flat = flatten_slug(normalized);
    if flat.is_empty() {
        "root".to_string()
    } else {
        flat
    }
}

/// [`old_flatten_prefix`] cut to `readable_prefix`: what the old scheme put in
/// a folder name once it capped the slug length.
pub(crate) fn legacy_flatten_prefix(normalized: &str) -> String {
    readable_prefix(&old_flatten_prefix(normalized)).to_string()
}

/// Whether the old-scheme folder name `<prefix>-<suffix>` could be this cwd's.
///
/// A prefix that is the whole flattened path takes any suffix: releases named
/// folders that way, with a `DefaultHasher` suffix (before 0.33.0) that cannot
/// be recomputed. A prefix cut by the length cap must carry this cwd's SHA-256
/// suffix, since other paths share the cut and every capped name was written
/// after the switch to SHA-256.
pub(crate) fn is_legacy_name(prefix: &str, suffix: &str, normalized: &str) -> bool {
    prefix == old_flatten_prefix(normalized)
        || (prefix == legacy_flatten_prefix(normalized)
            && suffix.eq_ignore_ascii_case(&sha_prefix(normalized)))
}

/// Split a folder name of the old scheme (`<old-flatten>-<16 hex>`) into its
/// flattened prefix and hash suffix. `None` for any other name.
pub(crate) fn split_legacy_name(name: &str) -> Option<(&str, &str)> {
    let (prefix, suffix) = name.rsplit_once('-')?;
    (is_hash_suffix(suffix) && !prefix.is_empty()).then_some((prefix, suffix))
}

fn is_hash_suffix(s: &str) -> bool {
    s.len() == CWD_SLUG_HASH_HEX_CHARS && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// Old-scheme sibling folders under `root` for `normalized`: directories named
/// `<old-flatten>-<16 hex>`, other than the plain and hashed names and never a
/// folder carrying a `cwd` marker (those are new-format).
fn legacy_candidates(
    root: &Path,
    normalized: &str,
    plain_slug: &str,
    chosen_slug: &str,
) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name == plain_slug || name == chosen_slug {
            continue;
        }
        let Some((prefix, suffix)) = split_legacy_name(name) else {
            continue;
        };
        if !is_legacy_name(prefix, suffix, normalized) {
            continue;
        }
        let path = entry.path();
        if path.join(CWD_MARKER_FILE).exists() {
            continue;
        }
        out.push(path);
    }
    out.sort();
    out
}

/// Decide which legacy candidates to adopt now and which to leave in place.
///
/// A candidate whose hash suffix equals this cwd's SHA-256 prefix is certainly
/// its own folder, so it is adopted even into an existing new folder. A lone
/// candidate with any 16-hex suffix is taken as this cwd's old folder (the
/// pre-2026-12-21 `DefaultHasher` suffix cannot be recomputed) when the new
/// folder does not exist yet. Otherwise — several unverifiable candidates, or
/// an existing new folder beside them — the candidates could belong to a cwd
/// whose old flattening collided, so none is guessed at.
fn select_legacy(
    candidates: &[PathBuf],
    normalized: &str,
    dest_exists: bool,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    if candidates.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let sha = sha_prefix(normalized);
    let (verified, unverified): (Vec<PathBuf>, Vec<PathBuf>) =
        candidates.iter().cloned().partition(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.rsplit_once('-'))
                .is_some_and(|(_, suffix)| suffix.eq_ignore_ascii_case(&sha))
        });
    if !verified.is_empty() {
        return (verified, unverified);
    }
    if !dest_exists && candidates.len() == 1 {
        return (candidates.to_vec(), Vec::new());
    }
    (Vec::new(), candidates.to_vec())
}

/// Move or merge `legacy` folders into `dest` and write `dest`'s `cwd` marker.
///
/// A lone source with no destination yet is renamed whole; otherwise every
/// source is merged into `dest` recursively, newer content winning on a name
/// clash and the newer destination file never deleted. A source still holding
/// an entry the merge does not copy (a symlink or other special file) is left
/// where it is and returned, so nothing is deleted unmerged. On a merge error
/// the sources stay where they are (a destination created here is removed
/// again).
pub(crate) fn adopt_legacy_folders(
    dest: &Path,
    legacy: &[PathBuf],
    normalized: &str,
) -> io::Result<Vec<PathBuf>> {
    if legacy.is_empty() {
        return Ok(Vec::new());
    }
    let leftover = if legacy.len() == 1 && !dest.exists() {
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match std::fs::rename(&legacy[0], dest) {
            Ok(()) => Vec::new(),
            // The destination appeared since the check (a concurrent
            // instance): merge into it instead.
            Err(_) if dest.is_dir() => merge_legacy_folders(dest, legacy)?,
            Err(error) => return Err(error),
        }
    } else {
        merge_legacy_folders(dest, legacy)?
    };
    write_cwd_marker(dest, normalized)?;
    Ok(leftover)
}

/// Merge every source into `dest`; returns the sources left in place because
/// they still hold entries the merge does not copy.
fn merge_legacy_folders(dest: &Path, sources: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    let created_dest = !dest.exists();
    let merged = (|| -> io::Result<Vec<bool>> {
        std::fs::create_dir_all(dest)?;
        let mut complete = Vec::with_capacity(sources.len());
        for source in sources {
            complete.push(merge_dir_into(source, dest)?);
        }
        Ok(complete)
    })();
    let complete = match merged {
        Ok(complete) => complete,
        Err(error) => {
            if created_dest {
                let _ = std::fs::remove_dir_all(dest);
            }
            return Err(error);
        }
    };
    let mut leftover = Vec::new();
    for (source, complete) in sources.iter().zip(complete) {
        if complete {
            let _ = std::fs::remove_dir_all(source);
        } else {
            leftover.push(source.clone());
        }
    }
    Ok(leftover)
}

/// Copy every plain file and directory under `src` into `dest`, keeping the
/// newer of two copies of a file unchanged-by-name. Returns `false` when some
/// entry was not copied (a symlink or other special file the merge skips), so
/// the caller leaves the source in place and reports it.
fn merge_dir_into(src: &Path, dest: &Path) -> io::Result<bool> {
    let mut complete = true;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let target = dest.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            std::fs::create_dir_all(&target)?;
            complete &= merge_dir_into(&path, &target)?;
        } else if file_type.is_file() {
            if source_is_newer(&path, &target)? {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::copy(&path, &target)?;
                // Keep the source's mtime on the copy, so a later source in
                // the same merge compares against the real age rather than the
                // copy's.
                if let Ok(mtime) = std::fs::metadata(&path).and_then(|m| m.modified())
                    && let Ok(file) = std::fs::File::options().write(true).open(&target)
                {
                    let _ = file.set_modified(mtime);
                }
            }
        } else {
            // Not copied (a symlink or special file): the source stays whole.
            complete = false;
        }
    }
    Ok(complete)
}

/// Whether `src` is newer than `dest` — true when `dest` does not exist yet.
/// Unreadable timestamps count as "not newer", so the destination is kept.
fn source_is_newer(src: &Path, dest: &Path) -> io::Result<bool> {
    let src_mtime = std::fs::metadata(src).and_then(|m| m.modified());
    let dest_mtime = match std::fs::metadata(dest).and_then(|m| m.modified()) {
        Ok(mtime) => mtime,
        Err(_) => return Ok(true),
    };
    Ok(src_mtime.is_ok_and(|mtime| mtime > dest_mtime))
}

/// Write the `cwd` marker naming `normalized` into `dir` (which must exist),
/// replacing any existing content atomically (temp file + rename).
pub(crate) fn write_cwd_marker(dir: &Path, normalized: &str) -> io::Result<()> {
    hrdr_llm::write_atomic(&dir.join(CWD_MARKER_FILE), normalized.as_bytes())
}

/// Display form of `dir`, with the home directory collapsed to `~`.
pub fn display_dir(dir: &Path) -> String {
    let s = dir.to_string_lossy();
    match crate::agents_dir::home_dir() {
        Some(home) => collapse_home(&s, &home.to_string_lossy()),
        None => s.into_owned(),
    }
}

/// Display form of `dir`, collapsing home before applying the chosen separators.
pub fn display_dir_with_style(dir: &Path, unix_style_paths: bool) -> String {
    hrdr_tools::display_path(Path::new(&display_dir(dir)), unix_style_paths)
}

/// Render a discovery source only when discovery supplied its raw path.
pub fn display_discovery_source(
    label: &str,
    path: Option<&Path>,
    unix_style_paths: bool,
) -> String {
    path.map_or_else(
        || label.to_string(),
        |path| display_dir_with_style(path, unix_style_paths),
    )
}

/// Collapse `home` at a path boundary in `path` to `~`. A prefix match alone
/// isn't enough: `home = /home/mx` would strip the `/home/mx` off
/// `/home/mxaddict/proj` too, collapsing it to the bogus `~addict/proj`. Only
/// collapse when the match lands on a path boundary — the prefix is the whole
/// string, or the next char is a separator. Pure, so it's testable without
/// touching the process-wide `HOME`.
fn collapse_home(path: &str, home: &str) -> String {
    if !home.is_empty()
        && let Some(rest) = path.strip_prefix(home)
        && (rest.is_empty() || rest.starts_with(std::path::is_separator))
    {
        return format!("~{rest}");
    }
    path.to_string()
}

/// Whether `cwd` (or an ancestor) is inside a git repo. `.git` may be a
/// directory (normal) or a regular file (worktrees/submodules); never followed
/// through a symlink, which could point at a share or a device.
pub fn in_git_repo(cwd: &std::path::Path) -> bool {
    cwd.ancestors().any(|d| {
        std::fs::symlink_metadata(d.join(".git")).is_ok_and(|meta| {
            let file_type = meta.file_type();
            !file_type.is_symlink() && (file_type.is_dir() || file_type.is_file())
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // The pinned suffixes are the first `CWD_SLUG_HASH_HEX_CHARS` hex digits of
    // `printf '%s' '<normalized cwd>' | sha256sum`, computed outside hrdr, so a
    // change to the hash or the normalization fails here instead of silently
    // moving a colliding or long folder.

    #[test]
    fn the_slug_replaces_only_separators_and_windows_rejected_characters() {
        assert_eq!(cwd_slug("/home/me/projects/foo"), "-home-me-projects-foo");
        // `_`, `.` and case are kept on Unix, so paths that used to flatten
        // alike keep readable, distinct folders.
        assert_eq!(
            cwd_slug_with("/home/me/My_Project.v2", false),
            "-home-me-My_Project.v2"
        );
        assert_ne!(cwd_slug("/work/foo-bar"), cwd_slug("/work/foo_bar"));
        // Characters Windows rejects become `-` on every platform.
        assert_eq!(
            cwd_slug(r#"/work/a:b"c|d?e*f<g>h"#),
            "-work-a-b-c-d-e-f-g-h"
        );
        // No hash suffix in the ordinary case.
        assert_eq!(cwd_slug("/home/me/projects/foo"), "-home-me-projects-foo");
    }

    #[test]
    fn an_empty_or_root_cwd_gets_the_readable_name_root() {
        assert_eq!(cwd_slug("/"), "root");
        assert_eq!(cwd_slug(""), "root");
        assert_eq!(cwd_slug("///"), "root");
    }

    #[test]
    fn a_windows_cwd_is_case_folded_and_backslash_split() {
        assert_eq!(
            normalize_cwd(r"C:\Users\Me\Proj", true),
            r"c:\users\me\proj"
        );
        assert_eq!(cwd_slug_with(r"C:\Users\Me\Proj", true), "c--users-me-proj");
        assert_eq!(cwd_slug_with(r"c:\users\me\proj", true), "c--users-me-proj");
        // Mixed separators fold too.
        assert_eq!(cwd_slug_with(r"C:/Users/Me\Proj", true), "c--users-me-proj");
    }

    #[test]
    fn a_non_windows_cwd_keeps_its_case_and_literal_backslash() {
        assert_eq!(normalize_cwd("/Home/Me", false), "/Home/Me");
        assert_eq!(cwd_slug_with("/Home/Me", false), "-Home-Me");
        assert_eq!(
            cwd_slug_with(r"C:\Users\Me\Proj", false),
            r"C-\Users\Me\Proj"
        );
    }

    #[test]
    fn cwd_slug_with_uses_the_platform_style_it_is_given() {
        assert_eq!(cwd_slug_with("/Home/Me/Proj", false), "-Home-Me-Proj");
        assert_eq!(cwd_slug_with("/Home/Me/Proj", true), "-home-me-proj");
        assert_ne!(
            cwd_slug_with(r"C:\Users\Me\Proj", false),
            cwd_slug_with(r"C:\Users\Me\Proj", true)
        );
    }

    #[test]
    fn one_windows_project_spelled_in_two_cases_gets_one_slug() {
        let slug = |cwd| cwd_slug_with(cwd, true);
        assert_eq!(slug(r"C:\Users\Me\Proj"), slug(r"c:\users\me\proj"));
        assert_eq!(slug(r"C:\Proj"), slug(r"c:\Proj"));
        // Case-sensitive filesystems keep directories that differ only in case
        // apart.
        assert_ne!(
            cwd_slug_with("/work/Proj", false),
            cwd_slug_with("/work/proj", false)
        );
    }

    // Home-boundary cases exercise the pure core without process-wide env mutation.

    #[test]
    fn explicit_style_collapses_home_before_rendering_and_preserves_identity() {
        let home = crate::agents_dir::home_dir().expect("sandbox home");
        let child = home.join("nested").join("child");
        let sibling = home.with_file_name(format!(
            "{}-other",
            home.file_name().unwrap().to_string_lossy()
        ));
        let raw = child.to_string_lossy().into_owned();
        let slug = cwd_slug(&raw);
        for style in [false, true] {
            assert_eq!(display_dir_with_style(&home, style), "~");
            let expected = if cfg!(windows) && !style {
                r"~\nested\child"
            } else {
                "~/nested/child"
            };
            assert_eq!(display_dir_with_style(&child, style), expected);
            let sibling_expected = if cfg!(windows) && style {
                sibling.to_string_lossy().replace('\\', "/")
            } else {
                sibling.to_string_lossy().into_owned()
            };
            assert_eq!(display_dir_with_style(&sibling, style), sibling_expected);
            assert_eq!(child.to_string_lossy(), raw);
            assert_eq!(cwd_slug(&raw), slug);
        }
    }

    #[cfg(unix)]
    #[test]
    fn explicit_style_preserves_unix_literal_backslashes() {
        let home = crate::agents_dir::home_dir().expect("sandbox home");
        let sibling = format!("{}\\literal", home.display());
        for style in [false, true] {
            assert_eq!(display_dir_with_style(Path::new(&sibling), style), sibling);
            assert_eq!(
                display_dir_with_style(&home.join(r"literal\name"), style),
                r"~/literal\name"
            );
        }
    }

    #[test]
    fn empty_home_does_not_collapse() {
        assert_eq!(collapse_home("/proj", ""), "/proj");
        assert_eq!(collapse_home("", ""), "");
    }

    #[cfg(windows)]
    #[test]
    fn windows_home_collapses_without_changing_suffix_separators() {
        let home = r"C:\Users\mx";
        assert_eq!(collapse_home(home, home), "~");
        assert_eq!(collapse_home(r"C:\Users\mx\proj", home), r"~\proj");
        assert_eq!(collapse_home(r"C:\Users\mx/proj\src", home), r"~/proj\src");
        assert_eq!(
            collapse_home(r"C:\Users\mxaddict\proj", home),
            r"C:\Users\mxaddict\proj"
        );
    }

    #[cfg(windows)]
    #[test]
    fn display_dir_uses_sandboxed_userprofile_without_home() {
        let home = std::env::var_os("HOME");
        let profile = std::env::var_os("USERPROFILE");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "paths::tests::display_dir_userprofile_child",
                "--ignored",
                "--nocapture",
            ])
            .env(hrdr_test_support::WINDOWS_USERPROFILE_CHILD_ENV, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "child failed: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(stdout.contains("USERPROFILE fallback assertions completed"));
        assert_eq!(std::env::var_os("HOME"), home);
        assert_eq!(std::env::var_os("USERPROFILE"), profile);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "run by display_dir_uses_sandboxed_userprofile_without_home in a private process"]
    fn display_dir_userprofile_child() {
        let root = hrdr_test_support::sandbox_root();
        assert_eq!(
            root,
            std::env::temp_dir().join(format!("hrdr-test-sandbox-{}", std::process::id()))
        );
        let home = root.join("home");
        assert!(std::env::var_os("HOME").is_none());
        assert!(std::env::var_os(hrdr_test_support::WINDOWS_USERPROFILE_CHILD_ENV).is_none());
        assert_eq!(
            std::env::var_os("USERPROFILE").as_deref(),
            Some(home.as_os_str())
        );
        for (var, dir) in [
            ("XDG_DATA_HOME", "data"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_RUNTIME_DIR", "runtime"),
        ] {
            let expected = root.join(dir);
            assert_eq!(std::env::var_os(var).as_deref(), Some(expected.as_os_str()));
            assert!(expected.is_dir());
            hrdr_test_support::assert_sandboxed(&expected);
        }
        assert!(home.is_dir());
        assert_eq!(display_dir(&home.join("child")), r"~\child");
        let sibling = root.join("home-other").join("child");
        assert_eq!(display_dir(&sibling), sibling.to_string_lossy());
        println!("USERPROFILE fallback assertions completed");
    }

    #[cfg(unix)]
    #[test]
    fn unix_literal_backslash_is_not_a_home_boundary() {
        assert_eq!(
            collapse_home(r"/home/mx\proj", "/home/mx"),
            r"/home/mx\proj"
        );
    }

    #[test]
    fn display_dir_collapses_home_at_a_path_boundary() {
        assert_eq!(collapse_home("/home/mx", "/home/mx"), "~");
        assert_eq!(collapse_home("/home/mx/proj", "/home/mx"), "~/proj");
    }

    /// Regression: a bare prefix match turned `/home/mxaddict/proj` (a sibling
    /// directory that merely starts with the same characters as HOME) into
    /// the bogus `~addict/proj` — `mx` is not a path component of
    /// `mxaddict`, so it must not collapse at all.
    #[test]
    fn display_dir_does_not_collapse_a_sibling_directory_sharing_a_prefix() {
        assert_eq!(
            collapse_home("/home/mxaddict/proj", "/home/mx"),
            "/home/mxaddict/proj"
        );
    }

    // ---- cwd_slug: length cap, collisions, marker, legacy adoption ----

    /// Resolve and claim `cwd`'s folder the way a writing caller does.
    fn ensure_for_test(root: &Path, cwd: &str) -> ProjectDir {
        claim_project_dir_with(root, cwd, cfg!(windows)).unwrap()
    }

    /// A long cwd's slug keeps a readable prefix and the full hash suffix
    /// within the component byte cap instead of overflowing the filesystem's
    /// name limit.
    #[test]
    fn a_long_cwd_slug_stays_within_the_component_byte_cap() {
        // A 437-char cwd of seven 56-char components, the shape reproduced on
        // Linux as ENAMETOOLONG during autosave.
        let components = vec!["project-".repeat(7); 7].join("/");
        let cwd = format!("/{}/{}", "w".repeat(37), components);
        assert_eq!(cwd.len(), 437);
        let slug = cwd_slug(&cwd);
        assert!(
            slug.len() <= CWD_SLUG_MAX_BYTES,
            "slug is {} bytes: {slug}",
            slug.len()
        );
        let digest = hrdr_llm::sha256_hex(cwd.as_bytes());
        assert!(slug.ends_with(&format!("-{}", &digest[..CWD_SLUG_HASH_HEX_CHARS])));
        assert!(slug.starts_with("-w"));
        // The cap holds in the Windows style too, and two case spellings of
        // one long path still agree there.
        let windows = format!(r"C:\{}", components.replace('/', r"\"));
        assert!(cwd_slug_with(&windows, true).len() <= CWD_SLUG_MAX_BYTES);
        assert_eq!(
            cwd_slug_with(&windows, true),
            cwd_slug_with(&windows.to_uppercase(), true)
        );
    }

    /// Two long cwds that share the readable prefix still get distinct slugs:
    /// the suffix hashes the full path, not the truncated prefix.
    #[test]
    fn two_long_cwds_get_distinct_slugs() {
        let room = CWD_SLUG_MAX_BYTES - CWD_SLUG_HASH_HEX_CHARS - 1;
        let shared = "a".repeat(CWD_SLUG_MAX_BYTES);
        let a = format!("/{shared}/one");
        let b = format!("/{shared}/two");
        let a_slug = cwd_slug(&a);
        let b_slug = cwd_slug(&b);
        let prefix = |cwd: &str, slug: &str| {
            slug.strip_suffix(&format!(
                "-{}",
                &hrdr_llm::sha256_hex(cwd.as_bytes())[..CWD_SLUG_HASH_HEX_CHARS]
            ))
            .unwrap()
            .to_string()
        };
        let a_prefix = prefix(&a, &a_slug);
        let b_prefix = prefix(&b, &b_slug);
        // Both prefixes are the same cut of their plain slugs, so only the
        // hash suffix can keep the slugs apart.
        assert_eq!(a_prefix, format!("-{}", "a".repeat(room - 1)));
        assert!(cwd_slug(&a).len() <= CWD_SLUG_MAX_BYTES);
        assert_eq!(a_prefix, b_prefix);
        assert!(a_slug.len() <= CWD_SLUG_MAX_BYTES);
        assert!(b_slug.len() <= CWD_SLUG_MAX_BYTES);
        assert_ne!(a_slug, b_slug);
    }

    /// A cut that lands on a dash drops the dash instead of leaving `--`
    /// before the hash suffix.
    #[test]
    fn a_cut_landing_on_a_dash_drops_the_trailing_dash() {
        let room = CWD_SLUG_MAX_BYTES - CWD_SLUG_HASH_HEX_CHARS - 1;
        // Plain slug `-` + `a*(room-2)` + `-` + `b*19`: over the cap, and the
        // byte at the cut is the dash.
        let tail = "b".repeat(CWD_SLUG_MAX_BYTES - room + 2);
        let cwd = format!("/{}/{tail}", "a".repeat(room - 2));
        let slug = cwd_slug(&cwd);
        let prefix = slug
            .strip_suffix(&format!("-{}", &hrdr_llm::sha256_hex(cwd.as_bytes())[..16]))
            .unwrap();
        assert_eq!(prefix, format!("-{}", "a".repeat(room - 2)));
        assert!(!slug.contains("--"), "dash left beside the suffix: {slug}");
    }

    /// A plain slug at the cap is kept whole without a suffix; the cap bites
    /// only past it, and never leaves a trailing dash before the hash suffix.
    #[test]
    fn an_ordinary_cwd_keeps_its_uncapped_slug() {
        let fits = format!("/work/{}", "a".repeat(CWD_SLUG_MAX_BYTES - 6));
        let slug = cwd_slug(&fits);
        assert_eq!(slug.len(), CWD_SLUG_MAX_BYTES);
        assert_eq!(slug, fits.replace('/', "-"));
        let over = format!("/work/{}", "a".repeat(CWD_SLUG_MAX_BYTES - 5));
        let slug = cwd_slug(&over);
        assert!(slug.len() <= CWD_SLUG_MAX_BYTES);
        let prefix = slug
            .strip_suffix(&format!(
                "-{}",
                &hrdr_llm::sha256_hex(over.as_bytes())[..16]
            ))
            .unwrap();
        assert!(!prefix.ends_with('-'));
    }

    /// Truncating a multi-byte cwd's slug never splits a character and never
    /// exceeds the cap.
    #[test]
    fn a_long_multibyte_cwd_slug_truncates_on_a_character_boundary() {
        let cwd = format!("/{}", "é".repeat(200));
        let slug = cwd_slug(&cwd);
        assert!(slug.len() <= CWD_SLUG_MAX_BYTES);
        let prefix = slug
            .strip_suffix(&format!("-{}", &hrdr_llm::sha256_hex(cwd.as_bytes())[..16]))
            .unwrap();
        assert!(prefix.starts_with('-'));
        assert!(prefix[1..].chars().all(|c| c == 'é'));
        assert!(prefix.len() < CWD_SLUG_MAX_BYTES - CWD_SLUG_HASH_HEX_CHARS);
    }

    /// A marker naming another cwd turns the plain slug into the hash-suffixed
    /// one; the marker names the folder's owner and the hashed folder carries
    /// its own marker.
    #[test]
    fn a_plain_folder_belonging_to_another_cwd_gets_the_hash_suffix() {
        let root = tempfile::tempdir().unwrap();
        // Both fold to the plain slug `-work-foo-bar`.
        let mine = "/work/foo-bar";
        let other = "/work/foo/bar";
        assert_eq!(cwd_slug(mine), cwd_slug(other));

        let a = ensure_for_test(root.path(), mine);
        assert_eq!(a.slug, "-work-foo-bar");
        assert_eq!(
            std::fs::read_to_string(a.path.join(CWD_MARKER_FILE)).unwrap(),
            mine
        );
        // A lookup sees the same folder for the owner and leaves it alone.
        assert_eq!(project_dir(root.path(), mine).path, a.path);

        let b = ensure_for_test(root.path(), other);
        let digest = hrdr_llm::sha256_hex(other.as_bytes());
        assert_eq!(b.slug, format!("-work-foo-bar-{}", &digest[..16]));
        assert_ne!(b.path, a.path);
        assert_eq!(
            std::fs::read_to_string(b.path.join(CWD_MARKER_FILE)).unwrap(),
            other
        );
        assert_eq!(
            std::fs::read_to_string(a.path.join(CWD_MARKER_FILE)).unwrap(),
            mine,
            "the owner's marker must not be overwritten"
        );
        // A read-only lookup resolves the hashed folder for the colliding cwd
        // too, without creating anything.
        assert_eq!(project_dir(root.path(), other).path, b.path);
    }

    /// A lookup never creates a folder or a marker for a cwd nothing was
    /// written for yet.
    #[test]
    fn a_lookup_does_not_create_a_folder() {
        let root = tempfile::tempdir().unwrap();
        let resolved = project_dir(root.path(), "/never/used");
        assert_eq!(resolved.slug, "-never-used");
        assert_eq!(resolved.path, root.path().join("-never-used"));
        assert!(!resolved.path.exists());
        assert!(resolved.legacy.is_empty());
        // `ensure` creates the folder and writes the marker.
        let ensured = ensure_for_test(root.path(), "/never/used");
        assert_eq!(ensured.path, resolved.path);
        assert!(ensured.path.is_dir());
        assert_eq!(
            std::fs::read_to_string(ensured.path.join(CWD_MARKER_FILE)).unwrap(),
            "/never/used"
        );
    }

    /// A lone old-scheme sibling (`<old-flatten>-<16 hex>`) is adopted into the
    /// new plain folder, marker written and contents kept.
    #[test]
    fn a_lone_legacy_folder_is_adopted_into_the_plain_folder() {
        let root = tempfile::tempdir().unwrap();
        let cwd = "/home/me/My_Proj";
        let legacy = root.path().join("home-me-my-proj-0123456789abcdef");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("note.md"), "old memory").unwrap();

        // Windows folds the case of both the folder name and the marker.
        let (slug, marker) = if cfg!(windows) {
            ("-home-me-my_proj", "/home/me/my_proj")
        } else {
            ("-home-me-My_Proj", cwd)
        };
        let resolved = project_dir(root.path(), cwd);
        assert_eq!(resolved.slug, slug);
        assert_eq!(resolved.path, root.path().join(slug));
        assert!(resolved.legacy.is_empty());
        assert!(!legacy.exists(), "the legacy folder was moved");
        assert_eq!(
            std::fs::read_to_string(resolved.path.join("note.md")).unwrap(),
            "old memory"
        );
        assert_eq!(
            std::fs::read_to_string(resolved.path.join(CWD_MARKER_FILE)).unwrap(),
            marker
        );
    }

    /// A legacy folder whose suffix is the cwd's SHA-256 prefix is certainly
    /// this cwd's own, so it is merged into an existing new folder.
    #[test]
    fn a_verified_legacy_folder_merges_into_an_existing_new_folder() {
        let root = tempfile::tempdir().unwrap();
        let cwd = "/home/me/proj";
        let new = root.path().join("-home-me-proj");
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(new.join("keep.md"), "newer").unwrap();
        std::fs::write(new.join(CWD_MARKER_FILE), cwd).unwrap();
        let digest = hrdr_llm::sha256_hex(cwd.as_bytes());
        let legacy = root.path().join(format!("home-me-proj-{}", &digest[..16]));
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("old.md"), "from the old folder").unwrap();

        let resolved = project_dir(root.path(), cwd);
        assert_eq!(resolved.path, new);
        assert!(
            !legacy.exists(),
            "the verified legacy folder is merged away"
        );
        assert_eq!(
            std::fs::read_to_string(new.join("old.md")).unwrap(),
            "from the old folder"
        );
        assert_eq!(
            std::fs::read_to_string(new.join("keep.md")).unwrap(),
            "newer"
        );
    }

    /// Several unverifiable candidates cannot be told apart from a colliding
    /// cwd's old folders: none is merged, all are reported, and nothing is
    /// created by a lookup.
    #[test]
    fn ambiguous_legacy_candidates_are_reported_and_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let cwd = "/home/me/proj";
        let one = root.path().join("home-me-proj-0123456789abcdef");
        let two = root.path().join("home-me-proj-fedcba9876543210");
        for dir in [&one, &two] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("memory.md"), dir.display().to_string()).unwrap();
        }

        let resolved = project_dir(root.path(), cwd);
        assert_eq!(resolved.slug, "-home-me-proj");
        assert_eq!(resolved.legacy, vec![one.clone(), two.clone()]);
        assert!(
            !resolved.path.exists(),
            "a lookup must not create the folder"
        );
        assert!(one.is_dir() && two.is_dir(), "no candidate was touched");

        // `ensure` creates and claims the plain folder but still leaves the
        // ambiguous candidates where they are and reports them.
        let ensured = ensure_for_test(root.path(), cwd);
        assert!(ensured.path.is_dir());
        assert_eq!(ensured.legacy, vec![one.clone(), two]);
        assert!(one.is_dir());
    }

    /// Merging several sources keeps the newer copy of a name clash, never
    /// deletes the newer destination, and removes the sources.
    #[test]
    fn merging_legacy_folders_keeps_the_newer_content() {
        let root = tempfile::tempdir().unwrap();
        let cwd = "/home/me/proj";
        let older = root.path().join("src-older");
        let newer = root.path().join("src-newer");
        let dest = root.path().join("-home-me-proj");
        std::fs::create_dir_all(&older).unwrap();
        std::fs::create_dir_all(&newer).unwrap();
        std::fs::write(older.join("both.md"), "stale").unwrap();
        std::fs::write(newer.join("both.md"), "fresh").unwrap();
        std::fs::create_dir_all(newer.join("subagents/s1")).unwrap();
        std::fs::write(newer.join("subagents/s1/a.jsonl"), "{}").unwrap();
        // An existing destination file newer than both sources must survive.
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("kept.md"), "kept").unwrap();
        std::fs::write(older.join("kept.md"), "old copy").unwrap();
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        for file in [older.join("both.md"), older.join("kept.md")] {
            std::fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(past)
                .unwrap();
        }

        let leftover = adopt_legacy_folders(&dest, &[older.clone(), newer.clone()], cwd).unwrap();
        assert!(leftover.is_empty(), "{leftover:?}");
        assert!(!older.exists() && !newer.exists());
        assert_eq!(
            std::fs::read_to_string(dest.join("both.md")).unwrap(),
            "fresh"
        );
        assert_eq!(
            std::fs::read_to_string(dest.join("kept.md")).unwrap(),
            "kept"
        );
        assert_eq!(
            std::fs::read_to_string(dest.join("subagents/s1/a.jsonl")).unwrap(),
            "{}"
        );
        assert_eq!(
            std::fs::read_to_string(dest.join(CWD_MARKER_FILE)).unwrap(),
            cwd
        );
    }

    /// A new-format folder (carrying a `cwd` marker) is never taken for an
    /// old-scheme sibling, even when its name happens to end in `-<16 hex>`.
    #[test]
    fn a_marked_folder_is_not_a_legacy_candidate() {
        let root = tempfile::tempdir().unwrap();
        let cwd = "/home/me/proj";
        // A plain folder whose name ends in 16 hex digits.
        let marked = root.path().join("-home-me-proj-0123456789abcdef");
        std::fs::create_dir_all(&marked).unwrap();
        std::fs::write(
            marked.join(CWD_MARKER_FILE),
            "/home/me/proj-0123456789abcdef",
        )
        .unwrap();
        let resolved = project_dir(root.path(), cwd);
        assert_eq!(resolved.slug, "-home-me-proj");
        assert!(resolved.legacy.is_empty(), "{:?}", resolved.legacy);
        assert!(marked.is_dir());
    }

    /// `.` and `..` are relative paths, not folder names: they must resolve to
    /// a child of the projects root, never to the root itself or its parent.
    #[test]
    fn dot_and_dotdot_cwds_never_escape_the_projects_root() {
        for cwd in [".", "..", "...", "....", "/.", "/.."] {
            assert_eq!(cwd_slug(cwd), "root", "{cwd}");
            assert_eq!(cwd_slug_with(cwd, true), "root", "{cwd}");
        }
        for cwd in [".", ".."] {
            let root = tempfile::tempdir().unwrap();
            let resolved = project_dir(root.path(), cwd);
            assert_eq!(resolved.path, root.path().join("root"), "{cwd}");
            let ensured = ensure_for_test(root.path(), cwd);
            assert_eq!(ensured.path, root.path().join("root"), "{cwd}");
            assert!(root.path().join("root").is_dir(), "{cwd}");
        }
        // Both in one root: the second cannot share the first's claimed folder,
        // so it takes the hash-suffixed sibling — still inside the root.
        let root = tempfile::tempdir().unwrap();
        let first = ensure_for_test(root.path(), ".");
        let second = ensure_for_test(root.path(), "..");
        assert_ne!(first.path, second.path);
        for path in [&first.path, &second.path] {
            assert!(path.starts_with(root.path()), "{path:?}");
            assert_ne!(path, root.path());
            assert_ne!(path, root.path().parent().unwrap());
        }
    }

    /// A slug is one portable path component: no trailing dot or space (Windows
    /// strips them, so names would collide) and no reserved device name.
    #[test]
    fn a_slug_is_a_portable_component_on_every_platform() {
        assert_eq!(cwd_slug("/work/proj."), "-work-proj");
        assert_eq!(cwd_slug("/work/proj "), "-work-proj");
        assert_eq!(cwd_slug("/work/proj. . ."), "-work-proj");
        assert_eq!(
            cwd_slug_with(r"C:\Users\me\proj...", true),
            "c--users-me-proj"
        );
        for name in ["CON", "nul", "COM1", "lpt9"] {
            let slug = cwd_slug_with(name, true);
            assert!(
                !hrdr_tools::is_windows_device_name(&slug),
                "{name} -> {slug} is still a Windows device name"
            );
            assert_eq!(slug, format!("{}-", name.to_lowercase()), "{name}");
        }
        // A dotted device name gets the dash inside its base, so the base is no
        // longer the device name either.
        assert_eq!(cwd_slug_with("CON.txt", true), "con-.txt");
        // A path whose own components spell a device name is not one itself.
        assert_eq!(cwd_slug_with(r"C:\work\CON", true), "c--work-con");
    }

    /// Two colliding cwds racing for the same plain folder end up in distinct
    /// claimed folders: one keeps the plain name, the other gets the hash
    /// suffix, and neither overwrites the other's marker.
    #[test]
    fn two_cwds_racing_for_one_plain_folder_claim_distinct_folders() {
        let root = tempfile::tempdir().unwrap();
        let mine = "/work/foo-bar";
        let other = "/work/foo/bar";
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for cwd in [mine, other] {
            let barrier = barrier.clone();
            let root = root.path().to_path_buf();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                let mut outcome = None;
                for _ in 0..20 {
                    let resolved = claim_project_dir_with(&root, cwd, cfg!(windows)).unwrap();
                    if let Some(previous) = &outcome {
                        assert_eq!(previous, &resolved.path, "{cwd} moved folders");
                    }
                    outcome = Some(resolved.path);
                }
                outcome.unwrap()
            }));
        }
        let paths: Vec<PathBuf> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_ne!(paths[0], paths[1], "the two cwds must not share a folder");
        assert!(
            paths
                .iter()
                .any(|path| path == &root.path().join("-work-foo-bar")),
            "one cwd keeps the plain folder: {paths:?}"
        );
        for (cwd, path) in [(mine, &paths[0]), (other, &paths[1])] {
            assert!(path.is_dir(), "{cwd}");
            assert_eq!(
                std::fs::read_to_string(path.join(CWD_MARKER_FILE)).unwrap(),
                cwd
            );
        }
    }

    /// A verified legacy folder for a colliding cwd is still adopted when the
    /// plain folder belongs to the other cwd: it lands in the hashed sibling
    /// and the plain folder's owner is left alone.
    #[test]
    fn a_verified_legacy_folder_beside_another_cwds_plain_folder_gets_the_hashed_name() {
        let root = tempfile::tempdir().unwrap();
        let mine = "/work/foo-bar";
        let other = "/work/foo/bar";
        let plain = root.path().join("-work-foo-bar");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("other.md"), "the other cwd's").unwrap();
        std::fs::write(plain.join(CWD_MARKER_FILE), other).unwrap();
        let digest = hrdr_llm::sha256_hex(mine.as_bytes());
        let legacy = root.path().join(format!(
            "work-foo-bar-{}",
            &digest[..CWD_SLUG_HASH_HEX_CHARS]
        ));
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("mine.md"), "my old memory").unwrap();

        let resolved = project_dir(root.path(), mine);
        let hashed_slug = format!("-work-foo-bar-{}", &digest[..CWD_SLUG_HASH_HEX_CHARS]);
        assert_eq!(resolved.slug, hashed_slug);
        assert_eq!(resolved.path, root.path().join(&hashed_slug));
        assert!(resolved.legacy.is_empty(), "{:?}", resolved.legacy);
        assert!(!legacy.exists(), "the verified legacy folder was adopted");
        assert_eq!(
            std::fs::read_to_string(resolved.path.join("mine.md")).unwrap(),
            "my old memory"
        );
        assert_eq!(
            std::fs::read_to_string(resolved.path.join(CWD_MARKER_FILE)).unwrap(),
            mine
        );
        assert_eq!(
            std::fs::read_to_string(plain.join(CWD_MARKER_FILE)).unwrap(),
            other,
            "the plain folder's marker is untouched"
        );
        assert!(plain.join("other.md").is_file());
    }

    /// A legacy source holding a symlink is not deleted after the merge skips
    /// the symlink: it stays whole and is returned, while its regular files and
    /// the other source still merge into the destination.
    #[test]
    fn a_legacy_folder_holding_a_symlink_is_left_in_place_while_its_files_merge() {
        let root = tempfile::tempdir().unwrap();
        let cwd = "/home/me/proj";
        let dest = root.path().join("-home-me-proj");
        let with_link = root.path().join("src-link");
        let plain_source = root.path().join("src-plain");
        std::fs::create_dir_all(&with_link).unwrap();
        std::fs::create_dir_all(&plain_source).unwrap();
        std::fs::write(with_link.join("note.md"), "from the linked source").unwrap();
        std::fs::write(plain_source.join("other.md"), "from the plain source").unwrap();
        let target = root.path().join("outside.md");
        std::fs::write(&target, "outside").unwrap();
        if !hrdr_test_support::symlink_or_skip(&target, &with_link.join("link.md")) {
            return;
        }

        let leftover =
            adopt_legacy_folders(&dest, &[with_link.clone(), plain_source.clone()], cwd).unwrap();
        assert_eq!(leftover, vec![with_link.clone()], "the source stays whole");
        assert!(with_link.is_dir());
        assert!(
            with_link.join("link.md").symlink_metadata().is_ok(),
            "the symlink is still there, not deleted with the source"
        );
        assert!(!plain_source.exists(), "the complete source is removed");
        assert_eq!(
            std::fs::read_to_string(dest.join("note.md")).unwrap(),
            "from the linked source"
        );
        assert_eq!(
            std::fs::read_to_string(dest.join("other.md")).unwrap(),
            "from the plain source"
        );
        assert_eq!(
            std::fs::read_to_string(dest.join(CWD_MARKER_FILE)).unwrap(),
            cwd
        );
    }

    /// A verified legacy folder is adopted even when it is the only candidate
    /// beside an existing new folder, as long as its suffix is this cwd's hash.
    #[test]
    fn a_lone_verified_legacy_folder_is_adopted_into_an_existing_new_folder() {
        let root = tempfile::tempdir().unwrap();
        let cwd = "/home/me/proj";
        let new = root.path().join("-home-me-proj");
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(new.join(CWD_MARKER_FILE), cwd).unwrap();
        let digest = hrdr_llm::sha256_hex(cwd.as_bytes());
        let legacy = root.path().join(format!("home-me-proj-{}", &digest[..16]));
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("old.md"), "old").unwrap();

        let resolved = project_dir(root.path(), cwd);
        assert_eq!(resolved.path, new);
        assert!(!legacy.exists());
        assert_eq!(std::fs::read_to_string(new.join("old.md")).unwrap(), "old");
    }

    /// An empty marker (an interrupted write) leaves the folder unclaimed:
    /// resolution keeps the plain folder, and claiming repairs the marker in
    /// place instead of sending the cwd to the hash-suffixed sibling.
    #[test]
    fn an_empty_marker_is_repaired_and_the_plain_folder_kept() {
        let root = tempfile::tempdir().unwrap();
        let cwd = "/home/me/proj";
        let plain = root.path().join("-home-me-proj");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join(CWD_MARKER_FILE), "  \n").unwrap();
        std::fs::write(plain.join("note.md"), "kept").unwrap();

        let resolved = project_dir(root.path(), cwd);
        assert_eq!(resolved.path, plain, "empty marker counts as unclaimed");
        assert_eq!(resolved.slug, "-home-me-proj");

        let claimed = claim_project_dir_with(root.path(), cwd, cfg!(windows)).unwrap();
        assert_eq!(claimed.path, plain);
        assert_eq!(
            std::fs::read_to_string(plain.join(CWD_MARKER_FILE)).unwrap(),
            cwd
        );
        assert_eq!(
            std::fs::read_to_string(plain.join("note.md")).unwrap(),
            "kept"
        );
        let names: Vec<String> = std::fs::read_dir(root.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["-home-me-proj".to_string()], "{names:?}");
    }

    /// An old folder for a long cwd carries the truncated flatten prefix; the
    /// on-demand resolver still recognises it and adopts it into the hashed
    /// name the long cwd gets.
    #[test]
    fn a_long_cwd_legacy_folder_matches_its_truncated_old_prefix() {
        let root = tempfile::tempdir().unwrap();
        let cwd = format!("/home/me/{}", "long-segment/".repeat(20));
        let normalized = normalize_cwd(&cwd, cfg!(windows)).into_owned();
        let prefix = legacy_flatten_prefix(&normalized);
        let suffix = sha_prefix(&normalized);
        let legacy = root.path().join(format!("{prefix}-{suffix}"));
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("note.md"), "old memory").unwrap();

        let plain = plain_slug_of_normalized(&normalized, cfg!(windows));
        assert!(plain.len() > CWD_SLUG_MAX_BYTES, "{plain}");
        let hashed = hashed_slug_of(&plain, &normalized);
        let resolved = project_dir(root.path(), &cwd);
        assert_eq!(resolved.slug, hashed);
        assert_eq!(resolved.path, root.path().join(&hashed));
        assert!(resolved.legacy.is_empty(), "{:?}", resolved.legacy);
        assert!(!legacy.exists(), "the truncated old folder was adopted");
        assert_eq!(
            std::fs::read_to_string(resolved.path.join("note.md")).unwrap(),
            "old memory"
        );
        assert_eq!(
            std::fs::read_to_string(resolved.path.join(CWD_MARKER_FILE)).unwrap(),
            cwd
        );
    }

    /// Other paths share a cut prefix, so a cut name with another suffix is not
    /// this cwd's, even as the only candidate.
    #[test]
    fn a_cut_legacy_folder_with_another_suffix_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let cwd = format!("/home/me/{}", "long-segment/".repeat(20));
        let normalized = normalize_cwd(&cwd, cfg!(windows)).into_owned();
        let prefix = legacy_flatten_prefix(&normalized);
        let other = root.path().join(format!("{prefix}-0123456789abcdef"));
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("note.md"), "another project's").unwrap();

        let resolved = project_dir(root.path(), &cwd);
        assert!(resolved.legacy.is_empty(), "{:?}", resolved.legacy);
        assert!(other.join("note.md").is_file(), "the folder stays");
        assert!(!resolved.path.exists(), "nothing was adopted");
    }

    /// Releases named an old folder from the whole flattened cwd, with no
    /// length cap, so a long cwd's folder is still recognised under that name.
    #[test]
    fn a_long_cwd_legacy_folder_named_before_the_length_cap_is_adopted() {
        let root = tempfile::tempdir().unwrap();
        let cwd = format!("/home/me/{}", "long-segment/".repeat(9));
        let normalized = normalize_cwd(&cwd, cfg!(windows)).into_owned();
        let prefix = old_flatten_prefix(&normalized);
        assert_ne!(prefix, legacy_flatten_prefix(&normalized), "{prefix}");
        let legacy = root.path().join(format!("{prefix}-0123456789abcdef"));
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("note.md"), "old memory").unwrap();

        let resolved = project_dir(root.path(), &cwd);
        assert!(resolved.legacy.is_empty(), "{:?}", resolved.legacy);
        assert!(!legacy.exists(), "the uncapped old folder was adopted");
        assert_eq!(
            std::fs::read_to_string(resolved.path.join("note.md")).unwrap(),
            "old memory"
        );
    }

    // ---- in_git_repo ----

    #[test]
    fn in_git_repo_detects_git_dir() {
        let dir = tempfile::tempdir().unwrap();
        // Without .git: not a git repo.
        assert!(!in_git_repo(dir.path()));
        // With .git directory: detected.
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        assert!(in_git_repo(dir.path()));
    }

    #[test]
    fn in_git_repo_detects_git_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".git"), "gitdir: ../common\n").unwrap();
        assert!(in_git_repo(dir.path()));
    }

    #[test]
    fn in_git_repo_does_not_follow_a_symlinked_git_marker() {
        let dir = tempfile::tempdir().unwrap();
        let real = tempfile::tempdir().unwrap();
        std::fs::create_dir(real.path().join(".git")).unwrap();
        let link = dir.path().join(".git");
        if !hrdr_test_support::symlink_or_skip(&real.path().join(".git"), &link) {
            return;
        }
        assert!(
            !in_git_repo(dir.path()),
            "a .git symlink must not make its parent a git repo"
        );
    }

    #[test]
    fn in_git_repo_detected_via_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let subdir = dir.path().join("a").join("b");
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        // A nested subdirectory should also be considered inside the repo.
        assert!(in_git_repo(&subdir));
    }
}
