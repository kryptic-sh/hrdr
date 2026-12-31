use std::fs::{
    File,
    OpenOptions,
};
use std::io::Write as _;
use std::path::{
    Path,
    PathBuf,
};
use std::sync::OnceLock;
use std::sync::atomic::{
    AtomicU64,
    Ordering,
};

use super::*;

/// Truncate `text` to `max` bytes on a char boundary, appending a marker that
/// tells the model output was cut.
pub fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let end = floor_char_boundary(text, max);
    let omitted = text.len() - end;
    format!(
        "{}\n\n… [output truncated, {omitted} bytes omitted]",
        &text[..end]
    )
}

/// Truncate to `max` bytes keeping the **head and tail** with the omission in
/// the middle. For shell output: build/test runs put the errors at the end, so
/// head-only truncation (plain [`truncate`]) would cut exactly what the model
/// needs. ~1/5 head, ~4/5 tail.
pub fn truncate_middle(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let (head_end, tail_start) = middle_bounds(text, max);
    let omitted = tail_start - head_end;
    format!(
        "{}

… [{omitted} bytes omitted from the middle — the end of the output follows] …

{}",
        &text[..head_end],
        &text[tail_start..]
    )
}

/// The head-end / tail-start byte offsets for a ~1/5-head, ~4/5-tail split at
/// `max` bytes (both on char boundaries). Shared by [`truncate_middle`] and
/// [`truncate_saved`].
fn middle_bounds(text: &str, max: usize) -> (usize, usize) {
    let head_target = max / 5;
    let tail_target = max - head_target;
    let head_end = floor_char_boundary(text, head_target);
    let mut tail_start = text.len() - tail_target;
    while !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    (head_end, tail_start)
}

/// Which end of the output to keep when truncating: `Head` (start; searches,
/// listings) or `Middle` (head + tail; shell output, where errors trail).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TruncateSide {
    Head,
    Middle,
}

/// Directory holding full copies of truncated tool output, **for this session
/// alone**.
///
/// Overflow files can contain anything a command touched — full shell output,
/// grep hits across the whole tree — so the path is private twice over:
///
/// 1. **Per user.** `$XDG_RUNTIME_DIR` when set (on Linux that is already a
///    per-user `0700` directory the login session provisions, so nesting under it
///    inherits the isolation for free); otherwise a login-name-suffixed
///    subdirectory of the system temp dir, created `0700` on unix. Belt and
///    braces: even if two users' names somehow collided, the directory the first
///    created is unreadable to the second by mode alone.
/// 2. **Per session** — `<per-user base>/s-<pid>-<8 hex rand>`, one per process,
///    which is what the previous single shared path got wrong. It is a *readable
///    root*, so a strictly-confined agent whose readable set is "its own working
///    directory and its own output dir" could otherwise read spooled output from
///    other sessions on other projects. Confinement that leaks every concurrent
///    session's shell output is not confinement.
///
/// Still under a well-known temp root on purpose: it is inside the confinement
/// every mode grants for scratch space, so the model can retrieve its own
/// overflow with `read` or its search tool.
///
/// Resolved once per process and cached: a session dir that changed mid-run would
/// strand the overflow pointers already in the model's context.
pub fn tool_output_dir() -> PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(isolated_tool_output_dir).clone()
}

/// A fresh per-agent tool-output directory beside the process-wide one: a
/// unique `<per-user base>/s-<pid>-<8 hex rand>` created 0700. Jailed agents use
/// one of these as their own readable output root instead of the shared session
/// directory, so one jailed agent cannot read another agent's saved output.
pub fn isolated_tool_output_dir() -> PathBuf {
    let base = tool_output_base();
    ensure_private_dir(&base);
    let dir = base.join(format!(
        "s-{}-{}",
        std::process::id(),
        crate::sandbox::rand_hex8()
    ));
    crate::sandbox::sweep_stale_session_dirs(&base, "s-", &dir);
    ensure_private_dir(&dir);
    dir
}

/// The per-user parent [`tool_output_dir`] puts its session directory inside.
fn tool_output_base() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        Some(runtime) => PathBuf::from(runtime).join("hrdr-tool-output"),
        None => std::env::temp_dir().join(format!("hrdr-tool-output-{}", user_scope())),
    }
}

/// A best-effort per-user scope string for the temp-dir fallback path: the
/// login name, so two local users sharing a temp dir land on different
/// directories instead of fighting over (or being blocked by) one owned by
/// whoever created it first.
fn user_scope() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "shared".to_string())
}

/// Create `dir` if needed and, on unix, restrict it to the owner (`0700`) —
/// re-applied on every call (cheap: one syscall) so a directory left behind
/// with looser permissions by an older version is tightened rather than
/// trusted.
#[cfg(unix)]
pub(crate) fn ensure_private_dir(dir: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    if std::fs::create_dir_all(dir).is_ok() {
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
}

/// Non-unix: no portable permission-bits equivalent, so just ensure it exists.
#[cfg(not(unix))]
pub(crate) fn ensure_private_dir(dir: &std::path::Path) {
    let _ = std::fs::create_dir_all(dir);
}

/// Truncate `text` to `max_bytes` **and** `max_lines` (whichever is hit first,
/// matching opencode's `tool_output` limits), but instead of *discarding* the
/// overflow, write the **full** output to [`tool_output_dir`] and point the
/// model at it (so it can `read` a range or search it rather than re-run
/// the tool). Falls back to a plain byte truncation if the file can't be
/// written. `label` tags the temp file (e.g. `"bash"`, `"grep"`).
pub fn truncate_saved(
    text: &str,
    max_bytes: usize,
    max_lines: usize,
    side: TruncateSide,
    label: &str,
    unix_style_paths: bool,
) -> String {
    truncate_saved_in(
        text,
        max_bytes,
        max_lines,
        side,
        label,
        &tool_output_dir(),
        unix_style_paths,
    )
}

/// What the overflow pointer tells the model to do with the saved file. A
/// frontend showing that pointer to a person takes this part off.
///
/// Names only `read`, which both default tool sets hold (the normal set and
/// the jail set). How a session searches the saved file differs — `grep` is
/// jail-only, and outside jail searching is the shell's job where a shell is
/// registered — so the hint leaves the search tool unnamed. Two cases it
/// cannot know, because no tool set reaches this module: an explicit `tools:`
/// allow-list that omits `read`, and a non-jail profile with no shell
/// registered (both recorded in the backlog).
pub const OVERFLOW_READ_HINT: &str = " — `read` it (with offset/limit) or search it \
     for the rest, don't re-run";

/// The standard overflow pointer shared by every tool that spills its full output
/// to a file: "full output (N lines, M bytes) saved to <path> — read or search it,
/// don't re-run", or a plain truncation marker when no file was saved. One string
/// for every tool that spills output, so the model always sees the same shape.
pub(crate) fn overflow_hint(
    saved: Option<&std::path::Path>,
    total_lines: usize,
    total_bytes: usize,
    unix_style_paths: bool,
) -> String {
    match saved {
        Some(p) => format!(
            "… [full output ({total_lines} lines, {total_bytes} bytes) saved to \
             {}{OVERFLOW_READ_HINT}] …",
            display_path(p, unix_style_paths)
        ),
        None => {
            format!("… [output truncated — {total_lines} lines, {total_bytes} bytes total] …")
        }
    }
}

/// Assemble a head + overflow-pointer + tail preview — the head+tail truncation
/// shape shared by `shell` and `truncate_saved`'s `Middle` side (the pointer
/// bridges the elided middle; the tail is dropped when empty, giving the `Head`
/// shape). `head`/`tail` are already-selected previews; `saved` is the
/// full-output file, if one was written.
pub(crate) fn overflow_preview(
    head: &str,
    tail: &str,
    saved: Option<&std::path::Path>,
    total_lines: usize,
    total_bytes: usize,
    unix_style_paths: bool,
) -> String {
    let hint = overflow_hint(saved, total_lines, total_bytes, unix_style_paths);
    let head = head.trim_end();
    let tail = tail.trim_start();
    if tail.is_empty() {
        format!("{head}\n\n{hint}")
    } else {
        format!("{head}\n\n{hint}\n\n{tail}")
    }
}

/// [`truncate_saved`] with an explicit overflow directory.
pub fn truncate_saved_in(
    text: &str,
    max_bytes: usize,
    max_lines: usize,
    side: TruncateSide,
    label: &str,
    dir: &std::path::Path,
    unix_style_paths: bool,
) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    // Within both caps: hand it back untouched.
    if lines.len() <= max_lines && text.len() <= max_bytes {
        return text.to_string();
    }
    let path = match save_overflow(dir, label, text) {
        Ok(p) => p,
        Err(_) => {
            // No file to point at — degrade to a plain byte truncation.
            return match side {
                TruncateSide::Head => truncate(text, max_bytes),
                TruncateSide::Middle => truncate_middle(text, max_bytes),
            };
        }
    };
    let (lines_n, bytes_n) = (lines.len(), text.len());
    match side {
        TruncateSide::Head => {
            let head = collect_lines(&lines, max_lines, max_bytes, false);
            overflow_preview(&head, "", Some(&path), lines_n, bytes_n, unix_style_paths)
        }
        // ~1/5 of each budget for the head, the rest for the tail (shell errors
        // trail), with the pointer bridging the gap.
        TruncateSide::Middle => {
            let head = collect_lines(&lines, max_lines / 5, max_bytes / 5, false);
            let tail = collect_lines(
                &lines,
                max_lines - max_lines / 5,
                max_bytes - max_bytes / 5,
                true,
            );
            overflow_preview(
                &head,
                &tail,
                Some(&path),
                lines_n,
                bytes_n,
                unix_style_paths,
            )
        }
    }
}

/// Join whole lines from the head (or tail, when `from_tail`) of `lines`, up to
/// `max_lines` lines and `max_bytes` bytes — whichever caps first. At least one
/// line is always kept so the preview is never empty, but a single line longer
/// than `max_bytes` is byte-truncated to fit: without that, one giant line (a
/// minified bundle, a single-line JSON log) would be returned whole and blow the
/// context the cap exists to protect.
pub(crate) fn collect_lines(
    lines: &[&str],
    max_lines: usize,
    max_bytes: usize,
    from_tail: bool,
) -> String {
    let mut taken: Vec<String> = Vec::new();
    let mut bytes = 0usize;
    let ordered: Vec<&&str> = if from_tail {
        lines.iter().rev().collect()
    } else {
        lines.iter().collect()
    };
    for line in ordered {
        if taken.len() >= max_lines {
            break;
        }
        let add = line.len() + usize::from(!taken.is_empty()); // + the newline
        if bytes + add > max_bytes {
            if taken.is_empty() {
                // The first line alone overshoots. Keep a byte-capped slice of it
                // (from the tail end when collecting the tail) rather than the
                // whole line.
                let budget = max_bytes.max(1);
                let slice = if from_tail {
                    let cut = line.len().saturating_sub(budget);
                    &line[floor_char_boundary(line, cut)..]
                } else {
                    &line[..floor_char_boundary(line, budget)]
                };
                taken.push(slice.to_string());
            }
            break;
        }
        taken.push((*line).to_string());
        bytes += add;
    }
    if from_tail {
        taken.reverse();
    }
    taken.join("\n")
}

/// Counter behind every overflow file name in this process. Shared across
/// labels and callers so no two files differ only in their label.
static OVERFLOW_SEQ: AtomicU64 = AtomicU64::new(1);

/// Create a fresh overflow file named `<label>-<n>.txt` under `dir` and return
/// its path with the open handle. Streaming callers (`shell`) keep writing
/// through the handle; [`save_overflow`] writes its whole text through the same
/// helper.
///
/// `n` comes from [`OVERFLOW_SEQ`], so numbers are unique across labels and
/// concurrent calls in the process. The file is opened with `create_new(true)`,
/// so an existing file or symlink at the candidate name is neither overwritten
/// nor followed: `AlreadyExists` tries the next number, and any other error is
/// returned.
pub(crate) fn create_overflow_file(dir: &Path, label: &str) -> std::io::Result<(PathBuf, File)> {
    create_overflow_file_with_counter(dir, label, &OVERFLOW_SEQ)
}

fn create_overflow_file_with_counter(
    dir: &Path,
    label: &str,
    counter: &AtomicU64,
) -> std::io::Result<(PathBuf, File)> {
    std::fs::create_dir_all(dir)?;
    let safe: String = label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    loop {
        let n = counter.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{safe}-{n}.txt"));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

/// Write `text` to a uniquely-named file under `dir` (created if needed),
/// returning the path. Best-effort prunes files older than 7 days first, so the
/// scratch dir can't grow without bound.
///
/// Called by [`truncate_saved`] and the `fetch` tool, both in this crate.
pub(crate) fn save_overflow(dir: &Path, label: &str, text: &str) -> std::io::Result<PathBuf> {
    prune_old_overflow(dir);
    let (path, mut file) = create_overflow_file(dir, label)?;
    file.write_all(text.as_bytes())?;
    Ok(path)
}

/// Remove overflow files older than 7 days (best-effort; ignores all errors).
fn prune_old_overflow(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(7 * 24 * 60 * 60);
    for entry in entries.flatten() {
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .map(|mtime| mtime < cutoff)
            .unwrap_or(false);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Cap search output at `max_matches` *matches*, appending a count of what
/// was dropped and how to narrow the search. Only `path:NN:…` lines count as
/// matches — `path-NN-…` context lines and `--` group separators (grep/rg
/// `-C` format) ride along with their match, so a context-grep isn't
/// over-counted.
pub fn cap_matches(out: &str, max_matches: usize) -> String {
    let total = out.lines().filter(|l| is_match_line(l)).count();
    if total <= max_matches {
        return out.trim_end().to_string();
    }
    let mut kept: Vec<&str> = Vec::new();
    let mut count = 0usize;
    for line in out.lines() {
        if is_match_line(line) {
            count += 1;
            if count > max_matches {
                break;
            }
        }
        kept.push(line);
    }
    let more = total - max_matches;
    format!(
        "{}\n… [{more} more matches — narrow the pattern or scope with path/glob]",
        kept.join("\n")
    )
}

/// Whether a search-output line is a match (`path:NN:…`) as opposed to a
/// `-C` context line (`path-NN-…`) or a `--` group separator.
fn is_match_line(line: &str) -> bool {
    let Some((_, rest)) = line.split_once(':') else {
        return false;
    };
    let Some((num, _)) = rest.split_once(':') else {
        return false;
    };
    !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit())
}

/// Collapse `s` to a single line (newlines → spaces) and truncate to `max`
/// **characters**, appending `…` if it was cut. For compact one-line previews
/// (tool-arg previews, status lines) — width-based, unlike the byte-based
/// [`truncate`].
pub fn truncate_inline(s: &str, max: usize) -> String {
    let one_line = s.replace('\n', " ");
    if one_line.chars().count() <= max {
        one_line
    } else {
        let head: String = one_line.chars().take(max).collect();
        format!("{head}…")
    }
}

/// Largest byte index `≤ max` that lies on a UTF-8 char boundary of `s`, so
/// `&s[..floor_char_boundary(s, max)]` never panics on multibyte text. Returns
/// `s.len()` when `max >= s.len()`. (std's `str::floor_char_boundary` is still
/// unstable, hence this helper.)
pub fn floor_char_boundary(s: &str, max: usize) -> usize {
    if max >= s.len() {
        return s.len();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- tool_output_dir private permissions ----

    #[cfg(unix)]
    #[test]
    fn ensure_private_dir_sets_0700_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("scoped-output");
        ensure_private_dir(&target);
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o700,
            "overflow dir must not be group/world accessible"
        );
        // Idempotent: calling again on an already-existing dir still holds.
        ensure_private_dir(&target);
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    /// The overflow dir is **per session**, not per user: it is a readable root,
    /// so one shared path let a strictly-confined agent read spooled shell output
    /// from every other session on the machine, including other projects.
    ///
    /// Asserted three ways, because each is a distinct way to get it wrong: the
    /// path is nested under the per-user base (so the mode-`0700` isolation still
    /// applies), it names this process, and it is stable within the process — a
    /// path that changed mid-run would strand every overflow pointer already in
    /// the model's context.
    #[test]
    fn the_overflow_dir_is_private_to_this_session() {
        let dir = tool_output_dir();
        let base = tool_output_base();
        assert!(
            dir.starts_with(&base),
            "{} must nest under the per-user base {}",
            dir.display(),
            base.display()
        );
        assert_ne!(dir, base, "the session dir must not BE the shared base");
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with(&format!("s-{}-", std::process::id())),
            "the session dir names this process: {name}"
        );
        assert_eq!(dir, tool_output_dir(), "and is stable within the process");
        assert!(dir.is_dir(), "created eagerly, so a spool can land in it");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for path in [base.as_path(), dir.as_path()] {
                let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "{} must be owner-only", path.display());
            }
        }
    }

    /// A dead session's spool is reaped, but not for a day — a resumed session is
    /// by definition one whose process is dead, and its restored context still
    /// points at "full output saved to <path>" inside that directory.
    #[test]
    fn a_dead_sessions_spool_survives_long_enough_to_resume() {
        let base = tempfile::tempdir().unwrap();
        // This process is alive, so its pid stands in for a live sibling session.
        let keep = base.path().join(format!("s-{}-keepme", std::process::id()));
        std::fs::create_dir_all(&keep).unwrap();
        // A pid nothing can be using, whose directory was touched just now.
        let recent = base.path().join(format!("s-{}-recent", i32::MAX));
        std::fs::create_dir_all(&recent).unwrap();
        let mine = base.path().join("s-999999-mine");

        crate::sandbox::sweep_stale_session_dirs(base.path(), "s-", &mine);
        assert!(keep.is_dir(), "a live session's spool is not ours to reap");
        assert!(
            recent.is_dir(),
            "a dead session's spool survives the resume window"
        );

        // Backdate it past the window and it goes.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 60 * 60);
        std::fs::set_times(&recent, std::fs::FileTimes::new().set_modified(old)).unwrap();
        crate::sandbox::sweep_stale_session_dirs(base.path(), "s-", &mine);
        assert!(!recent.exists(), "an old dead session's spool is reaped");
    }

    // ---- floor_char_boundary ----

    #[test]
    fn floor_char_boundary_never_splits_multibyte() {
        // "£" is 2 bytes (0xC2 0xA3). Byte index 1 is mid-codepoint.
        let s = "a£b"; // bytes: a(1) £(2) b(1) = 4 bytes
        assert_eq!(floor_char_boundary(s, 100), 4); // max ≥ len → len
        assert_eq!(floor_char_boundary(s, 4), 4);
        assert_eq!(floor_char_boundary(s, 2), 1); // byte 2 is mid-'£' → back to 1
        assert_eq!(floor_char_boundary(s, 1), 1);
        assert_eq!(floor_char_boundary(s, 0), 0);
        // The returned index is always safe to slice at.
        for max in 0..=s.len() + 2 {
            let end = floor_char_boundary(s, max);
            assert!(s.is_char_boundary(end));
            let _ = &s[..end]; // must not panic
        }
    }

    // ---- truncate ----

    #[test]
    fn truncate_under_max_returns_unchanged() {
        let text = "hello world";
        assert_eq!(truncate(text, 100), text);
    }

    #[test]
    fn truncate_exact_max_returns_unchanged() {
        // text.len() == max is the boundary; no marker should be added.
        let text = "abcde";
        assert_eq!(truncate(text, 5), text);
    }

    #[test]
    fn truncate_over_max_adds_marker() {
        let text = "abcdefghij"; // 10 bytes
        let out = truncate(text, 5);
        assert!(out.starts_with("abcde"), "prefix wrong: {out}");
        assert!(out.contains("[output truncated"), "marker missing: {out}");
        assert!(out.contains("5 bytes omitted"), "byte count missing: {out}");
    }

    #[test]
    fn truncate_does_not_split_multibyte_char() {
        // '£' is U+00A3, encoded as 0xC2 0xA3 (2 bytes in UTF-8).
        // "££££" = 8 bytes. Setting max = 3 would land mid-codepoint at byte 3;
        // the implementation must back up to byte 2 (the only char boundary ≤ 3).
        let text = "££££";
        assert_eq!(text.len(), 8);
        let out = truncate(text, 3);
        // Output must be valid UTF-8 (no panic or replacement bytes).
        assert!(std::str::from_utf8(out.as_bytes()).is_ok());
        // The prefix must start with exactly one '£' (2 bytes kept).
        assert!(
            out.starts_with('£'),
            "expected at least one '£' in output: {out}"
        );
        // Must contain the truncation marker.
        assert!(out.contains("[output truncated"), "marker missing: {out}");
    }

    #[test]
    fn truncate_middle_keeps_head_and_tail() {
        let text = format!(
            "HEAD-MARKER
{}
TAIL-ERROR-LINE",
            "x".repeat(50_000)
        );
        let out = truncate_middle(&text, 10_000);
        assert!(out.starts_with("HEAD-MARKER"));
        assert!(out.ends_with("TAIL-ERROR-LINE"), "tail must survive");
        assert!(out.contains("bytes omitted from the middle"));
        assert!(out.len() < 11_000);
        // Under the cap: untouched.
        assert_eq!(truncate_middle("short", 100), "short");
    }

    #[test]
    fn overflow_pointer_styles_preserve_saved_bytes() {
        for unix_style_paths in [true, false] {
            for side in [TruncateSide::Head, TruncateSide::Middle] {
                let temp = tempfile::tempdir().unwrap();
                let dir = if cfg!(unix) {
                    temp.path().join(r"literal\backslash")
                } else {
                    temp.path().join("nested")
                };
                std::fs::create_dir(&dir).unwrap();
                let text = "C:\\head/mixed\nsecond\nthird\nfourth\nC:\\tail/mixed";
                let out = truncate_saved_in(text, 1000, 2, side, "grep", &dir, unix_style_paths);
                let files: Vec<_> = std::fs::read_dir(&dir)
                    .unwrap()
                    .map(|entry| entry.unwrap())
                    .collect();
                assert_eq!(files.len(), 1);
                let path = files[0].path();
                assert_eq!(std::fs::read(&path).unwrap(), text.as_bytes());
                let raw = path.display().to_string();
                let label = if cfg!(windows) {
                    if unix_style_paths {
                        raw.replace('\\', "/")
                    } else {
                        raw.replace('/', "\\")
                    }
                } else {
                    assert!(raw.contains(r"literal\backslash"));
                    raw
                };
                let hint = format!(
                    "… [full output (5 lines, {} bytes) saved to {label} — `read` it (with offset/limit) or search it for the rest, don't re-run] …",
                    text.len()
                );
                let expected = match side {
                    TruncateSide::Head => format!("C:\\head/mixed\nsecond\n\n{hint}"),
                    TruncateSide::Middle => format!("\n\n{hint}\n\nfourth\nC:\\tail/mixed"),
                };
                assert_eq!(out, expected);
            }
        }
    }

    /// The overflow notice names only tools the agent actually holds.
    ///
    /// The built-in `grep` is jail-only (`JAIL_ONLY_TOOLS`) — outside jail a
    /// shell session searches through its shell — so a notice telling a shell
    /// session to `grep` the saved file points at a tool it never had. Checked
    /// against the two mode profiles the agent's registry starts from, and
    /// against the rendered notice rather than the constant.
    #[test]
    fn the_overflow_notice_names_only_tools_the_agent_holds() {
        let mut shell_profile = ToolRegistry::with_defaults_for(SandboxMode::Write);
        shell_profile.drop_jail_only_tools();
        let mut jail_profile = ToolRegistry::with_defaults_for(SandboxMode::Jail);
        jail_profile.cap_to_jail_set();

        // The profiles really differ in the search tools they hold, so the check
        // below is not pinning the same set twice.
        assert!(
            shell_profile.get("grep").is_none(),
            "a shell profile holds no `grep` tool"
        );
        assert!(
            jail_profile.get("grep").is_some(),
            "a jailed profile holds `grep`"
        );

        let overflow = overflow_hint(Some(Path::new("/tmp/x")), 1, 1, true);
        for (profile, registry) in [
            ("shell profile", &shell_profile),
            ("jailed profile", &jail_profile),
        ] {
            assert_notice_names_only_held_tools(
                profile,
                registry,
                "the overflow notice",
                &overflow,
            );
        }

        // `fetch` is dropped from jail, so its description is checked against
        // the profile that offers it.
        let fetch_cap = crate::WebFetchTool.parameters()["properties"]["max_chars"]["description"]
            .as_str()
            .expect("fetch's `max_chars` description")
            .to_string();
        assert_notice_names_only_held_tools(
            "shell profile",
            &shell_profile,
            "fetch's `max_chars` description",
            &fetch_cap,
        );
    }

    /// Assert every tool `notice` names in backticks is one the agent holding
    /// `registry` has, and that there is such a name to check at all.
    fn assert_notice_names_only_held_tools(
        profile: &str,
        registry: &ToolRegistry,
        what: &str,
        notice: &str,
    ) {
        let held: Vec<&str> = registry.all_tools().iter().map(|t| t.name()).collect();
        let named = backticked_tool_names(notice);
        assert!(
            named.contains(&"read"),
            "{profile}: {what} still points at `read`: {notice}"
        );
        for name in named {
            assert!(
                held.contains(&name),
                "{profile}: {what} names `{name}`, which the agent does not hold \
                 (holds: {held:?}): {notice}"
            );
        }
    }

    /// Backticked bare identifiers in a notice — how a notice names a tool.
    fn backticked_tool_names(text: &str) -> Vec<&str> {
        text.split('`')
            .enumerate()
            .filter(|(i, part)| {
                i % 2 == 1
                    && !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b == b'_' || b.is_ascii_digit())
            })
            .map(|(_, part)| part)
            .collect()
    }

    #[test]
    fn truncate_saved_persists_overflow_and_points_at_it() {
        let dir = tempfile::tempdir().unwrap();
        let text = format!("HEAD\n{}\nTAIL", "x".repeat(50_000));

        // Head mode: keeps the start, saves the full output, points at the file.
        // Generous line cap so the byte cap is what bites here.
        let out = truncate_saved_in(
            &text,
            10_000,
            100_000,
            TruncateSide::Head,
            "grep",
            dir.path(),
            false,
        );
        assert!(out.starts_with("HEAD"));
        assert!(out.contains("full output"));
        assert!(out.contains("read"));
        // Exactly one overflow file, containing the FULL text verbatim.
        let files: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert_eq!(files.len(), 1);
        assert_eq!(std::fs::read_to_string(files[0].path()).unwrap(), text);
        // The saved path is named after the label and referenced in the output.
        let name = files[0].file_name().to_string_lossy().into_owned();
        assert!(name.starts_with("grep-"));
        assert!(out.contains(&files[0].path().display().to_string()));

        // Middle mode keeps head and tail around the pointer.
        let mid = truncate_saved_in(
            &text,
            10_000,
            100_000,
            TruncateSide::Middle,
            "bash",
            dir.path(),
            false,
        );
        assert!(mid.starts_with("HEAD"));
        assert!(mid.trim_end().ends_with("TAIL"), "tail must survive");
    }

    /// Saved-output names are short enough for the model to copy: the label and
    /// a decimal counter, with no timestamp or extra separator.
    #[test]
    fn overflow_file_name_is_label_and_counter_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = save_overflow(dir.path(), "grep", "data").unwrap();
        let name = path.file_name().unwrap().to_str().unwrap();
        let digits = name
            .strip_prefix("grep-")
            .and_then(|rest| rest.strip_suffix(".txt"))
            .unwrap_or_else(|| panic!("expected grep-<n>.txt, got {name}"));
        assert!(!digits.is_empty(), "missing counter: {name}");
        assert!(
            digits.bytes().all(|b| b.is_ascii_digit()),
            "name must be label-<decimal>.txt (no stamp or extra fields): {name}"
        );

        // Labels are still reduced to ASCII alphanumerics and `-`.
        let path = save_overflow(dir.path(), "weird label/x.y", "data").unwrap();
        let name = path.file_name().unwrap().to_str().unwrap();
        let digits = name
            .strip_prefix("weird-label-x-y-")
            .and_then(|rest| rest.strip_suffix(".txt"))
            .unwrap_or_else(|| panic!("expected weird-label-x-y-<n>.txt, got {name}"));
        assert!(
            !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()),
            "sanitized label name must keep only alphanumerics and '-': {name}"
        );
    }

    #[test]
    fn the_overflow_helper_takes_one_counter_across_labels() {
        let dir = tempfile::tempdir().unwrap();
        let counter = AtomicU64::new(1);
        let (first, _first_file) =
            create_overflow_file_with_counter(dir.path(), "grep", &counter).unwrap();
        let (second, _second_file) =
            create_overflow_file_with_counter(dir.path(), "fetch", &counter).unwrap();
        assert_eq!(first.file_name().unwrap().to_str().unwrap(), "grep-1.txt");
        assert_eq!(second.file_name().unwrap().to_str().unwrap(), "fetch-2.txt");
    }

    #[test]
    fn an_existing_file_or_dangling_symlink_is_skipped_and_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let counter = AtomicU64::new(1);
        let existing = dir.path().join("grep-1.txt");
        std::fs::write(&existing, "original").unwrap();
        #[cfg(unix)]
        let (link, missing, expected) = {
            let link = dir.path().join("grep-2.txt");
            let missing = dir.path().join("symlink-target-never-created");
            std::os::unix::fs::symlink(&missing, &link).unwrap();
            (link, missing, "grep-3.txt")
        };
        #[cfg(not(unix))]
        let expected = "grep-2.txt";

        let (path, mut file) =
            create_overflow_file_with_counter(dir.path(), "grep", &counter).unwrap();
        file.write_all(b"fresh").unwrap();
        drop(file);
        assert_eq!(path.file_name().unwrap().to_str().unwrap(), expected);
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "original");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "fresh");
        #[cfg(unix)]
        {
            assert!(
                std::fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "a dangling symlink at the candidate name must be left in place"
            );
            assert!(
                !missing.exists(),
                "the spill must not follow the symlink and create its target"
            );
        }
    }

    #[test]
    fn concurrent_saves_take_distinct_numbers_and_write_their_own_content() {
        let dir = tempfile::tempdir().unwrap();
        let n = 16usize;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(n));
        let mut handles = Vec::new();
        for i in 0..n {
            let dir = dir.path().to_path_buf();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                let label = if i % 2 == 0 { "grep" } else { "fetch" };
                let content = format!("content-{i}");
                barrier.wait();
                let path = save_overflow(&dir, label, &content).unwrap();
                (path, label, content)
            }));
        }
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let mut numbers = std::collections::HashSet::new();
        let mut paths = std::collections::HashSet::new();
        for (path, label, content) in &results {
            let name = path.file_name().unwrap().to_str().unwrap();
            let number: u64 = name
                .strip_prefix(&format!("{label}-"))
                .and_then(|rest| rest.strip_suffix(".txt"))
                .unwrap_or_else(|| panic!("expected {label}-<n>.txt, got {name}"))
                .parse()
                .unwrap_or_else(|_| panic!("expected a decimal counter in {name}"));
            assert!(
                numbers.insert(number),
                "counter value {number} was reused across labels or concurrent saves: {name}"
            );
            assert!(
                paths.insert(path.clone()),
                "duplicate path: {}",
                path.display()
            );
            assert_eq!(std::fs::read_to_string(path).unwrap(), *content);
        }
        assert_eq!(numbers.len(), n);
        assert_eq!(dir.path().read_dir().unwrap().count(), n);
    }

    #[test]
    fn truncate_saved_caps_on_lines_too() {
        let dir = tempfile::tempdir().unwrap();
        // 5000 short lines: well under any byte cap, but over the line cap.
        let text = (0..5000)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let out = truncate_saved_in(
            &text,
            10_000_000,
            2000,
            TruncateSide::Head,
            "grep",
            dir.path(),
            false,
        );
        // Truncated by lines (kept the head), full copy saved, pointer present.
        assert!(out.starts_with("line 0"));
        assert!(out.contains("5000 lines"));
        assert!(out.lines().count() <= 2000 + 3); // preview + hint lines
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn truncate_saved_bounds_a_single_giant_line() {
        let dir = tempfile::tempdir().unwrap();
        // One 500 KB line, no newlines (minified bundle / single-line JSON log).
        let text = "x".repeat(500_000);
        let out = truncate_saved_in(
            &text,
            10_000,
            2000,
            TruncateSide::Head,
            "bash",
            dir.path(),
            false,
        );
        // The preview must be bounded, not the whole half-megabyte line.
        assert!(
            out.len() < 20_000,
            "single-line preview must be bounded, got {} bytes",
            out.len()
        );
        assert!(out.contains("full output"));
        // Middle mode (bash) must also stay bounded and not duplicate the line.
        let mid = truncate_saved_in(
            &text,
            10_000,
            2000,
            TruncateSide::Middle,
            "bash",
            dir.path(),
            false,
        );
        assert!(
            mid.len() < 20_000,
            "single-line middle preview must be bounded, got {} bytes",
            mid.len()
        );
    }

    #[test]
    fn truncate_saved_leaves_small_output_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let text = r"C:\original/mixed\output";
        for unix_style_paths in [true, false] {
            assert_eq!(
                truncate_saved_in(
                    text,
                    100,
                    100,
                    TruncateSide::Head,
                    "grep",
                    dir.path(),
                    unix_style_paths
                ),
                text
            );
        }
        // No file written when nothing overflowed.
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
    }

    #[test]
    fn cap_matches_limits_and_counts() {
        let out: String = (0..300)
            .map(|i| {
                format!(
                    "f.rs:{i}:hit
"
                )
            })
            .collect();
        let capped = cap_matches(&out, 200);
        assert_eq!(capped.lines().count(), 201); // 200 matches + marker
        assert!(
            capped.ends_with("[100 more matches — narrow the pattern or scope with path/glob]")
        );
        // Under the cap: untouched (minus trailing newline).
        assert_eq!(
            cap_matches(
                "a:1:x
b:2:y
",
                200
            ),
            "a:1:x
b:2:y"
        );
    }

    #[test]
    fn cap_matches_ignores_context_lines_and_separators() {
        // Context lines (dash format) and `--` separators don't count as
        // matches; each kept match keeps its surrounding context.
        let ctx_out =
            "f.rs-1-a\nf.rs:2:hit\nf.rs-3-b\n--\nf.rs-9-c\nf.rs:10:hit\n--\nf.rs:20:hit\n";
        let capped = cap_matches(ctx_out, 2);
        assert!(capped.contains("f.rs:2:hit") && capped.contains("f.rs:10:hit"));
        assert!(!capped.contains("f.rs:20:hit"));
        assert!(capped.contains("[1 more matches"));
        assert!(
            capped.contains("f.rs-9-c"),
            "context of kept match survives"
        );
        // Untouched when matches (not lines) are under the cap.
        assert_eq!(cap_matches(ctx_out, 3), ctx_out.trim_end());
    }
}
