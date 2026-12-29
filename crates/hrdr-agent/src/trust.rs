//! Trust on first use, per working directory.
//!
//! A project's `AGENTS.md` and its `.hrdr/commands` are instructions that reach the
//! model, and they arrive from a checkout the user may have done nothing but
//! clone. The question "should this directory's files steer my agent?" has one
//! honest answer and it is not a heuristic over the file contents: it is the
//! user's. So the bare TUI asks, once per directory, and remembers the yes.
//!
//! **Only the yes.** The store is a list of trusted directories, so declining
//! leaves no record and the question comes back next time — a standing reminder
//! rather than a decision that quietly sticks. Declining is not a dead end: the
//! session opens jailed (the TUI after a decline, or an explicit `jail`
//! sandbox), `hrdr models` proceeds untrusted so its agent files are not read,
//! while `hrdr run` refuses an untrusted directory before any model call.
//!
//! **Exact paths, never ancestors.** Trusting `~/Projects` must not trust
//! `~/Projects/something-i-just-cloned`, which is precisely the directory whose
//! instructions have never been read by anyone. Every directory is its own
//! answer.

use std::io::Write;
use std::path::{
    Path,
    PathBuf,
};

use anyhow::{
    Context,
    Result,
};

/// The store, under the XDG data dir: one directory per line.
///
/// Data rather than cache: losing it is safe by construction (a cleared store
/// means the question is asked again), but it is not disposable enough to sit
/// where the package caches are writable — a `write`-mode shell must not be
/// able to add a trusted folder. The data dir is the one the sandbox keeps
/// default writable roots off. The old cache location is neither migrated nor
/// read (pre-1.0): the user is asked again once.
const TRUSTED_DIRS_FILE: &str = "trusted-dirs";

/// Path to the trusted-directory store, or `None` when no data dir resolves.
pub fn trusted_dirs_path() -> Option<PathBuf> {
    hjkl_xdg::data_dir("hrdr")
        .ok()
        .map(|d| d.join(TRUSTED_DIRS_FILE))
}

/// The stored form of `dir`: symlinks resolved, so one directory has one
/// spelling and a symlink into a trusted tree does not inherit its answer.
///
/// Falls back to the path as given when it cannot be canonicalized (it does not
/// exist yet, or is unreadable) — a path that cannot be resolved cannot match a
/// stored entry either, so the failure direction is "ask again", not "trust".
fn key(dir: &Path) -> String {
    std::fs::canonicalize(dir)
        .unwrap_or_else(|_| dir.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// Every directory in the store. Missing file, unreadable file and empty file
/// are all the same answer: nothing is trusted yet. So is a link planted at the
/// store's path: like [`trust`], the read refuses to follow it, so a list kept
/// elsewhere cannot vouch for anything.
fn stored() -> Vec<String> {
    use std::io::Read;

    let Some(p) = trusted_dirs_path() else {
        return Vec::new();
    };
    let Ok(mut f) = hrdr_llm::owner_only_options_no_follow().read(true).open(p) else {
        return Vec::new();
    };
    if !f.metadata().is_ok_and(|m| m.file_type().is_file()) {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    if f.read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    // Only newline-terminated lines are entries: a tail cut off by a crash or a
    // full disk is a fragment, never a path the user approved. A complete path
    // left without its newline (a hand edit, or the old bug) is asked about
    // again — the safe direction. Reading bytes keeps a tail cut inside a
    // multi-byte character from discarding every earlier entry; an invalid
    // UTF-8 line is skipped.
    let Some(end) = bytes.iter().rposition(|&b| b == b'\n') else {
        return Vec::new();
    };
    bytes[..end]
        .split(|&b| b == b'\n')
        .filter_map(|line| std::str::from_utf8(line).ok())
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// Has the user vouched for exactly this directory?
///
/// Exact match on the canonical path. A parent being trusted says nothing about
/// a child, by design — see the module note.
pub fn is_trusted(dir: &Path) -> bool {
    let k = key(dir);
    stored().contains(&k)
}

/// Directories trusted for this process only — the `--trust` / `--trust-always`
/// flags and the interactive prompt's trusted answer. Canonical keys, the same
/// spelling the store uses, never written to disk unless recorded.
static PROCESS_TRUSTED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Trust `dir` for this process only. Writes nothing: the store is untouched, so
/// the next start treats the directory as untrusted again (the TUI asks,
/// `hrdr run` refuses, `hrdr models` says its agent files are not read) as if
/// it had never been trusted.
pub fn trust_for_process(dir: &Path) {
    let k = key(dir);
    let mut trusted = PROCESS_TRUSTED.lock().unwrap_or_else(|p| p.into_inner());
    if !trusted.contains(&k) {
        trusted.push(k);
    }
}

/// Has `dir` been trusted for this process only? Exact canonical match, like
/// [`is_trusted`].
pub fn is_trusted_for_process(dir: &Path) -> bool {
    let k = key(dir);
    PROCESS_TRUSTED
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .contains(&k)
}

/// The answer `/cwd` and session resume use: the store's answer, or this
/// process's answer (a trust flag or the prompt's trusted answer) for the same
/// directory.
pub fn is_trusted_for_session(dir: &Path) -> bool {
    is_trusted(dir) || is_trusted_for_process(dir)
}

/// Record `dir` as trusted. Idempotent against the store: trusting an
/// already-stored directory rewrites nothing. A directory trusted only for this
/// process ([`trust_for_process`]) is still recorded here, so a future `/trust`
/// command can still make the answer stick.
///
/// Appends rather than rewriting, so a second hrdr session answering the same
/// question at the same moment cannot lose the first one's entry — the whole
/// line (with its newline) goes out in one append `write_all`, not split across
/// writes like the old `writeln!`. One write per short line is not an
/// atomicity guarantee across filesystems. `stored` trusts only
/// newline-terminated lines. A store whose last line lacks a newline (a crash
/// or a full disk, or the old two-write append) gets a `\0\n` separator: no
/// path can contain a NUL, so the fragment neither joins this entry nor matches
/// one. A complete path left without its newline is asked about again — the
/// safe direction. The file is created owner-only: it decides which
/// directories may steer this user's agent.
pub fn trust(dir: &Path, unix_style_paths: bool) -> Result<()> {
    let path = trusted_dirs_path().context("no data directory to store trusted directories in")?;
    let k = key(dir);
    // A path containing a line break would split its own entry in the
    // newline-delimited store and could never match again — refuse to record
    // it rather than silently corrupting the file (fail-safe: the directory is
    // not remembered and the next start treats it as untrusted again, as today's
    // corrupted-entry outcome, minus the corruption).
    if k.contains(['\n', '\r']) {
        anyhow::bail!("cannot trust a directory whose path contains a newline");
    }
    if stored().contains(&k) {
        return Ok(());
    }
    // Owner-only like the store file itself: the list decides which
    // directories may steer this user's agent.
    if let Some(parent) = path.parent() {
        crate::auth::create_dir_owner_only(parent).with_context(|| {
            format!(
                "creating {}",
                hrdr_tools::display_path(parent, unix_style_paths)
            )
        })?;
    }
    // No-follow: a link planted at the store's path is refused rather than
    // written through. Unix fails the open itself; Windows opens the link,
    // which the file-type check below then refuses.
    let mut f = hrdr_llm::owner_only_options_no_follow()
        .read(true)
        .append(true)
        .create(true)
        .open(&path)
        .with_context(|| {
            format!(
                "opening {}",
                hrdr_tools::display_path(&path, unix_style_paths)
            )
        })?;
    if !f.metadata()?.file_type().is_file() {
        anyhow::bail!(
            "{} is not a regular file",
            hrdr_tools::display_path(&path, unix_style_paths)
        );
    }
    let mut line = String::new();
    if ends_mid_line(&mut f).with_context(|| {
        format!(
            "reading {}",
            hrdr_tools::display_path(&path, unix_style_paths)
        )
    })? {
        line.push_str("\0\n");
    }
    line.push_str(&k);
    line.push('\n');
    f.write_all(line.as_bytes()).with_context(|| {
        format!(
            "writing {}",
            hrdr_tools::display_path(&path, unix_style_paths)
        )
    })?;
    Ok(())
}

/// Whether `f` is non-empty and does not end in a newline: the torn-line
/// fragment a crash, a full disk (or the old two-write append) can leave behind.
pub(crate) fn ends_mid_line(f: &mut std::fs::File) -> std::io::Result<bool> {
    use std::io::{
        Read,
        Seek,
        SeekFrom,
    };

    if f.metadata()?.len() == 0 {
        return Ok(false);
    }
    f.seek(SeekFrom::End(-1))?;
    let mut last = [0u8; 1];
    f.read_exact(&mut last)?;
    Ok(last[0] != b'\n')
}

/// What the user chose when asked about a directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustChoice {
    /// Open normally; the directory's instructions are loaded and its tools run.
    Trusted,
    /// Open jailed: read the tree, run nothing from it. Not recorded.
    Untrusted,
    /// Do not open at all.
    Cancel,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Restore the named env vars when dropped.
    struct EnvRestore(Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl EnvRestore {
        fn save(vars: &[&'static str]) -> Self {
            let saved = vars
                .iter()
                .map(|var| (*var, std::env::var_os(var)))
                .collect();
            Self(saved)
        }
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            // SAFETY: the guard is created inside `with_test_env`'s lock and
            // drops before the lock guard.
            unsafe {
                for (var, value) in &self.0 {
                    match value {
                        Some(value) => std::env::set_var(var, value),
                        None => std::env::remove_var(var),
                    }
                }
            }
        }
    }

    #[test]
    fn trust_store_path_styles() {
        for style in [true, false] {
            for scenario in ["creating", "opening", "success"] {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "trust::tests::trust_store_path_child",
                        "--ignored",
                        "--nocapture",
                    ])
                    .env("HRDR_TRUST_STORE_STYLE", style.to_string())
                    .env("HRDR_TRUST_STORE_SCENARIO", scenario)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{style} {scenario}: {}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
    }

    #[test]
    #[ignore = "isolated trust-store child"]
    fn trust_store_path_child() {
        let style: bool = std::env::var("HRDR_TRUST_STORE_STYLE")
            .unwrap()
            .parse()
            .unwrap();
        let scenario = std::env::var("HRDR_TRUST_STORE_SCENARIO").unwrap();
        let store = trusted_dirs_path().unwrap();
        let sandbox = PathBuf::from(std::env::var_os("HRDR_TEST_SANDBOX").unwrap());
        assert!(store.starts_with(&sandbox));
        let dir = sandbox.join(if cfg!(unix) {
            r"literal\name"
        } else {
            "project"
        });
        std::fs::create_dir(&dir).unwrap();
        assert!(!is_trusted(&dir));
        if scenario == "success" {
            let expected = format!("{}\n", dir.canonicalize().unwrap().to_string_lossy());
            trust(&dir, style).unwrap();
            assert!(is_trusted(&dir));
            assert_eq!(std::fs::read(&store).unwrap(), expected.as_bytes());
            trust(&dir, !style).unwrap();
            assert!(is_trusted(&dir));
            assert_eq!(std::fs::read(&store).unwrap(), expected.as_bytes());
        } else {
            let operand = if scenario == "creating" {
                std::fs::write(store.parent().unwrap(), b"obstruction").unwrap();
                store.parent().unwrap()
            } else {
                assert_eq!(scenario, "opening");
                std::fs::create_dir_all(&store).unwrap();
                store.as_path()
            };
            let raw = operand.to_string_lossy();
            let label = if cfg!(windows) && style {
                raw.replace('\\', "/")
            } else {
                raw.into_owned()
            };
            let error = trust(&dir, style).unwrap_err();
            assert_eq!(error.to_string(), format!("{scenario} {label}"));
            assert!(!is_trusted(&dir));
        }
    }

    /// The store is read from the data directory only (pre-1.0, no migration).
    #[test]
    fn the_store_is_read_from_the_data_directory_only() {
        hrdr_test_support::with_test_env(|tmp| {
            let _restore = EnvRestore::save(&["XDG_CACHE_HOME"]);
            let cache = tempfile::tempdir().unwrap();
            // SAFETY: created inside `with_test_env`'s lock, restored on drop
            // before the lock is released.
            unsafe {
                std::env::set_var("XDG_CACHE_HOME", cache.path());
            }
            let dir = tempfile::tempdir().unwrap();
            let entry = format!("{}\n", key(dir.path()));
            let old_dir = cache.path().join("hrdr");
            std::fs::create_dir_all(&old_dir).unwrap();
            std::fs::write(old_dir.join("trusted-dirs"), &entry).unwrap();
            assert!(
                !is_trusted(dir.path()),
                "the old cache store must not be read"
            );
            let new_dir = tmp.path().join("data").join("hrdr");
            std::fs::create_dir_all(&new_dir).unwrap();
            std::fs::write(new_dir.join("trusted-dirs"), &entry).unwrap();
            assert!(is_trusted(dir.path()), "the data-dir store is the one read");
        });
    }

    #[test]
    fn an_unknown_directory_is_not_trusted_and_trusting_it_sticks() {
        hrdr_test_support::with_test_env(|_| {
            let dir = tempfile::tempdir().unwrap();
            assert!(!is_trusted(dir.path()), "nothing is trusted to begin with");
            trust(dir.path(), true).unwrap();
            assert!(is_trusted(dir.path()));
        });
    }

    /// The whole reason the match is exact: a directory cloned into a trusted
    /// parent is exactly the one nobody has read.
    #[test]
    fn trusting_a_parent_does_not_trust_a_child() {
        hrdr_test_support::with_test_env(|_| {
            let parent = tempfile::tempdir().unwrap();
            let child = parent.path().join("just-cloned");
            std::fs::create_dir(&child).unwrap();

            trust(parent.path(), true).unwrap();

            assert!(is_trusted(parent.path()));
            assert!(
                !is_trusted(&child),
                "a child of a trusted directory must be answered on its own"
            );
        });
    }

    /// The store's directory is created owner-only, like the store file.
    #[cfg(unix)]
    #[test]
    fn the_store_directory_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        hrdr_test_support::with_test_env(|_| {
            let dir = tempfile::tempdir().unwrap();
            trust(dir.path(), true).unwrap();
            let parent = trusted_dirs_path().unwrap();
            let mode = std::fs::metadata(parent.parent().unwrap())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700, "{mode:o}");
        });
    }

    /// Trusting twice must not append twice — the store is a set.
    #[test]
    fn trusting_twice_records_one_entry() {
        hrdr_test_support::with_test_env(|_| {
            let dir = tempfile::tempdir().unwrap();
            trust(dir.path(), true).unwrap();
            trust(dir.path(), true).unwrap();
            let text = std::fs::read_to_string(trusted_dirs_path().unwrap()).unwrap();
            assert_eq!(text.lines().filter(|l| !l.trim().is_empty()).count(), 1);
        });
    }

    /// A symlink into a trusted tree is not a way to borrow its answer: both
    /// spellings resolve to the same canonical path, so the answer is the same
    /// one, not a second one.
    #[test]
    fn a_symlink_resolves_to_the_directory_it_points_at() {
        hrdr_test_support::with_test_env(|_| {
            let real = tempfile::tempdir().unwrap();
            let link_parent = tempfile::tempdir().unwrap();
            let link = link_parent.path().join("link");
            if !hrdr_test_support::symlink_or_skip(real.path(), &link) {
                return;
            }

            trust(&link, true).unwrap();
            assert!(
                is_trusted(real.path()),
                "the link was stored as its target, so the target reads as trusted"
            );
        });
    }

    /// A link planted at the store's own path is refused, not written
    /// through: its target is neither created nor appended to.
    #[test]
    fn a_symlinked_store_is_not_written_through() {
        hrdr_test_support::with_test_env(|_| {
            let path = trusted_dirs_path().unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let elsewhere = tempfile::tempdir().unwrap();
            let target = elsewhere.path().join("target");
            if !hrdr_test_support::symlink_or_skip(&target, &path) {
                return;
            }
            let dir = tempfile::tempdir().unwrap();

            assert!(trust(dir.path(), true).is_err());
            assert!(!target.exists(), "the link's target was never created");
        });
    }

    /// A link planted at the store's path is not read through either: a list
    /// kept elsewhere, naming a directory, does not make it trusted.
    #[test]
    fn a_symlinked_store_is_not_read_through() {
        hrdr_test_support::with_test_env(|_| {
            let path = trusted_dirs_path().unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let elsewhere = tempfile::tempdir().unwrap();
            let target = elsewhere.path().join("target");
            std::fs::write(&target, format!("{}\n", key(dir.path()))).unwrap();
            if !hrdr_test_support::symlink_or_skip(&target, &path) {
                return;
            }

            assert!(!is_trusted(dir.path()));
        });
    }

    /// No store yet is the same answer as an empty one, not an error.
    #[test]
    fn a_missing_store_trusts_nothing() {
        hrdr_test_support::with_test_env(|_| {
            let dir = tempfile::tempdir().unwrap();
            assert!(trusted_dirs_path().is_some_and(|p| !p.exists()));
            assert!(!is_trusted(dir.path()));
        });
    }

    /// `--trust` is process-only: it writes nothing, and `trust()` (what a
    /// future `/trust` command will use) can still record the directory in the
    /// store afterwards.
    #[test]
    fn trusting_for_process_is_not_recorded_and_the_store_can_still_record_it() {
        hrdr_test_support::with_test_env(|_| {
            let dir = tempfile::tempdir().unwrap();

            assert!(!is_trusted(dir.path()));
            trust_for_process(dir.path());
            assert!(is_trusted_for_process(dir.path()));
            assert!(is_trusted_for_session(dir.path()));
            assert!(
                !is_trusted(dir.path()),
                "process trust writes nothing to the store"
            );
            assert!(trusted_dirs_path().is_some_and(|p| !p.exists()));

            trust(dir.path(), true).unwrap();
            assert!(
                is_trusted(dir.path()),
                "the store still records a process-trusted directory"
            );
            assert!(is_trusted_for_process(dir.path()));
        });
    }

    /// Process trust is exact like the store: a child of a process-trusted
    /// directory is answered on its own.
    #[test]
    fn process_trust_is_not_inherited_by_a_child() {
        hrdr_test_support::with_test_env(|_| {
            let parent = tempfile::tempdir().unwrap();
            let child = parent.path().join("just-cloned");
            std::fs::create_dir(&child).unwrap();
            trust_for_process(parent.path());

            assert!(is_trusted_for_process(parent.path()));
            assert!(!is_trusted_for_process(&child));
            assert!(!is_trusted_for_session(&child));
        });
    }

    /// A path containing a line break would split its own entry in the
    /// newline-delimited store and never match again, so trusting it is refused
    /// up front rather than silently corrupting the store. The path is NOT
    /// created: such a name is legal on Unix (POSIX allows `\n` in a file name —
    /// the premise of the guard) but illegal on Windows, and the guard fires on
    /// the path string before any filesystem access either way.
    #[test]
    fn trusting_a_path_with_a_newline_is_refused() {
        hrdr_test_support::with_test_env(|_| {
            let parent = tempfile::tempdir().unwrap();
            let weird = parent.path().join("bad\nname");

            let err = trust(&weird, true).unwrap_err();
            assert!(
                err.to_string().contains("newline"),
                "the error should name the reason: {err}"
            );
            assert!(
                !stored().contains(&key(&weird)),
                "the refused path must not be recorded in the store"
            );
        });
    }

    /// Concurrent recordings must not interleave into one joined line: that
    /// loses both folders and could even spell a third directory nobody
    /// approved. Each entry lands whole on its own line.
    #[test]
    fn concurrent_trusts_each_land_on_their_own_line() {
        hrdr_test_support::with_test_env(|_| {
            let dirs: Vec<_> = (0..24).map(|_| tempfile::tempdir().unwrap()).collect();
            let expected: std::collections::BTreeSet<String> =
                dirs.iter().map(|d| key(d.path())).collect();
            let path = trusted_dirs_path().unwrap();
            // One race is timing-dependent; fresh synchronized attempts make the
            // old two-write append fail here every run rather than by luck.
            for attempt in 0..50 {
                let _ = std::fs::remove_file(&path);
                let barrier = std::sync::Barrier::new(dirs.len());
                std::thread::scope(|scope| {
                    let barrier = &barrier;
                    for dir in &dirs {
                        scope.spawn(move || {
                            barrier.wait();
                            trust(dir.path(), true).unwrap();
                        });
                    }
                });
                let text = std::fs::read_to_string(&path).unwrap();
                let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
                assert_eq!(
                    lines.len(),
                    dirs.len(),
                    "attempt {attempt}: one line per folder: {text:?}"
                );
                let recorded: std::collections::BTreeSet<&str> = lines.iter().copied().collect();
                assert_eq!(
                    recorded,
                    expected.iter().map(String::as_str).collect(),
                    "attempt {attempt}: every folder, nothing else: {text:?}"
                );
            }
        });
    }

    /// A store left ending mid-line — by a crash or a full disk during the
    /// old two-write append — must neither be trusted itself nor swallow the
    /// next entry. A complete path left without its newline (a hand edit, or
    /// the old bug) is asked about again: the safe direction.
    #[test]
    fn a_torn_store_tail_does_not_swallow_the_next_entry() {
        hrdr_test_support::with_test_env(|_| {
            let path = trusted_dirs_path().unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            // A real folder's path with its newline cut off: a cut-off path for its
            // child, and an unterminated last entry for itself.
            let cut_dir = tempfile::tempdir().unwrap();
            let cut = key(cut_dir.path());
            std::fs::write(&path, &cut).unwrap();
            assert!(
                !is_trusted(cut_dir.path()),
                "an unterminated entry is not trusted"
            );
            assert_eq!(stored(), Vec::<String>::new());
            let dir = tempfile::tempdir().unwrap();

            trust(dir.path(), true).unwrap();

            assert!(is_trusted(dir.path()));
            assert!(
                !is_trusted(cut_dir.path()),
                "the cut-off fragment must stay untrusted"
            );
            let k = key(dir.path());
            let fragment = format!("{cut}\0");
            let text = std::fs::read_to_string(&path).unwrap();
            let lines: Vec<&str> = text.lines().collect();
            assert_eq!(lines, [fragment.as_str(), k.as_str()], "{text:?}");
        });
    }

    /// A tail cut inside a multi-byte character is invalid UTF-8: reading the
    /// store as bytes keeps every earlier entry, and the new one still lands
    /// and reads back.
    #[test]
    fn a_tail_cut_inside_a_multibyte_character_keeps_earlier_entries() {
        hrdr_test_support::with_test_env(|_| {
            let path = trusted_dirs_path().unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let good = tempfile::tempdir().unwrap();
            let mut bytes = format!("{}\n", key(good.path())).into_bytes();
            bytes.extend_from_slice(&[0xe2, 0x82]);
            std::fs::write(&path, &bytes).unwrap();

            assert!(
                is_trusted(good.path()),
                "the entry before the cut tail stays trusted"
            );
            let fresh = tempfile::tempdir().unwrap();
            trust(fresh.path(), true).unwrap();
            assert!(is_trusted(good.path()));
            assert!(
                is_trusted(fresh.path()),
                "the new entry is recorded and reads back"
            );
        });
    }

    /// Entries are paths, not tokens: trimming would make a store line for
    /// `/foo ` answer for `/foo` (and drop a leading space). Only the `\r` a
    /// hand edit on Windows may leave before the newline is stripped.
    #[test]
    fn stored_entries_are_not_trimmed() {
        hrdr_test_support::with_test_env(|_| {
            let path = trusted_dirs_path().unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "/foo \n /bar\n/baz\r\n").unwrap();

            assert_eq!(stored(), ["/foo ", " /bar", "/baz"]);
        });
    }
}
