//! One-time adoption of project folders keyed by an earlier cwd-slug scheme.
//!
//! `sessions/` and `memory/projects/` used to hold folders named
//! `<flattened>-<16 hex>` (lowercase, every non-alphanumeric folded to `-`, a
//! hash of the cwd appended). The current rule names a folder after the cwd
//! itself (`paths::project_dir`), so the old folders would sit invisible. At
//! startup the first hrdr instance to take `.cwd-migration.lock` under the data
//! root moves or merges every old sessions folder whose session files record
//! its cwd — and the project-memory folder that shares its slug — into the new
//! folder; a memory folder with no sessions folder naming its cwd is left for
//! on-demand adoption when that cwd is resolved.

use std::collections::{
    BTreeMap,
    BTreeSet,
    HashMap,
};
use std::path::{
    Path,
    PathBuf,
};

use crate::paths::{
    CWD_MARKER_FILE,
    adopt_legacy_folders,
    is_legacy_name,
    normalize_cwd,
    project_dir_path_with,
    split_legacy_name,
};
use crate::session::{
    OPEN_LOCK_ACQUIRE_ATTEMPTS,
    SESSION_LOCK_LEASE_FIELD,
    STALE_LOCK_AGE_SECS,
    remove_open_lock_file_if_owned,
    write_leased_lock_content,
};

/// Name of the lock file guarding the migration, under the data root beside
/// `sessions/` and `memory/`.
const MIGRATION_LOCK_NAME: &str = ".cwd-migration.lock";

/// Folders already reported as unattributable, one path per line, under the
/// data root: a folder the sweep can never fix (an orphan memory folder, a
/// session folder whose files name no cwd) is reported once, not on every
/// launch, while a move that failed is reported again on the next retry.
const MIGRATION_REPORTED_NAME: &str = ".cwd-migration.reported";

/// What one migration sweep did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LegacyMigrationReport {
    /// Old folders moved or merged into their new-format folder: `(old, new)`.
    pub migrated: Vec<(PathBuf, PathBuf)>,
    /// Old folders left where they are, each with the reason.
    pub skipped: Vec<String>,
    /// This start did not sweep: another live instance held the migration lock,
    /// or there was no data root to sweep yet (the lock is not created there),
    /// or the lock could not be created.
    pub locked: bool,
}

impl LegacyMigrationReport {
    /// Human-readable lines naming what happened, or none when the sweep had
    /// nothing to do (or this start was skipped).
    pub fn notice_lines(&self) -> Vec<String> {
        if self.locked {
            return Vec::new();
        }
        let mut lines = Vec::new();
        if !self.migrated.is_empty() {
            lines.push(format!(
                "migrated {} older project folder{} to the new cwd layout:",
                self.migrated.len(),
                plural(self.migrated.len())
            ));
            for (old, new) in &self.migrated {
                lines.push(format!("  {} → {}", old.display(), new.display()));
            }
        }
        if !self.skipped.is_empty() {
            lines.push(format!(
                "left {} older project folder{} in place:",
                self.skipped.len(),
                plural(self.skipped.len())
            ));
            for skipped in &self.skipped {
                lines.push(format!("  {skipped}"));
            }
        }
        lines
    }
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// Guard for the migration lock file, released on drop (success or failure).
struct MigrationLock {
    lock_path: PathBuf,
    pid: u32,
    created: Option<u64>,
}

impl Drop for MigrationLock {
    fn drop(&mut self) {
        remove_open_lock_file_if_owned(&self.lock_path, self.pid, self.created);
    }
}

/// Take the migration lock without waiting: `None` when another live instance
/// holds it (or the lock cannot be created), so this instance skips the sweep.
fn acquire_migration_lock(data_root: &Path) -> Option<MigrationLock> {
    // Never create the data root here: a subcommand with no hrdr state yet
    // must not invent one just to lock a sweep with nothing to do.
    if !data_root.is_dir() {
        return None;
    }
    let lock_path = data_root.join(MIGRATION_LOCK_NAME);
    for _ in 0..OPEN_LOCK_ACQUIRE_ATTEMPTS {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(mut file) => {
                let (pid, created) = write_leased_lock_content(&mut file);
                drop(file);
                return Some(MigrationLock {
                    lock_path,
                    pid,
                    created,
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if crate::store_lock::is_stale_lock(
                    &lock_path,
                    STALE_LOCK_AGE_SECS,
                    SESSION_LOCK_LEASE_FIELD,
                ) {
                    let _ = std::fs::remove_file(&lock_path);
                    continue;
                }
                return None;
            }
            Err(_) => return None,
        }
    }
    None
}

/// Migrate every old-scheme project folder under `sessions_root` and
/// `memory_projects_root` (when given) that can be tied to its cwd.
///
/// Non-blocking and idempotent: an instance that finds the lock held skips the
/// sweep (`locked`), an instance with no data root yet (or one whose lock
/// cannot be created) also reports `locked` and sweeps nothing, a second run
/// after success finds nothing to move, and a folder that cannot be attributed
/// or moved is left in place and reported.
pub fn migrate_legacy_project_dirs(
    sessions_root: &Path,
    memory_projects_root: Option<&Path>,
) -> LegacyMigrationReport {
    let data_root = sessions_root.parent().unwrap_or(sessions_root);
    let Some(_lock) = acquire_migration_lock(data_root) else {
        return LegacyMigrationReport {
            locked: true,
            ..Default::default()
        };
    };
    run_migration(sessions_root, memory_projects_root)
}

/// Sweep state threaded through the folder walk: the report being built, the
/// paths already reported (so a folder the sweep can never finish is reported
/// once), and whether that set grew and needs saving.
struct SweepState<'a> {
    report: &'a mut LegacyMigrationReport,
    reported: &'a mut BTreeSet<String>,
    reported_changed: &'a mut bool,
}

impl SweepState<'_> {
    /// Record a skipped folder the sweep cannot fix on a retry, reporting it
    /// only the first time its path is seen.
    fn report_skip_once(&mut self, path: &Path, line: String) {
        let key = path.display().to_string();
        if self.reported.insert(key) {
            *self.reported_changed = true;
            self.report.skipped.push(line);
        }
    }
}

fn run_migration(
    sessions_root: &Path,
    memory_projects_root: Option<&Path>,
) -> LegacyMigrationReport {
    let mut report = LegacyMigrationReport::default();
    let windows = cfg!(windows);
    let data_root = sessions_root.parent().unwrap_or(sessions_root);
    let mut reported = load_reported(data_root);
    let mut reported_changed = false;
    let mut state = SweepState {
        report: &mut report,
        reported: &mut reported,
        reported_changed: &mut reported_changed,
    };

    // Old sessions folders, each tied to the cwd its session files record.
    let mut by_cwd: BTreeMap<String, (String, Vec<PathBuf>)> = BTreeMap::new();
    let mut cwd_by_folder_name: HashMap<String, String> = HashMap::new();
    for (name, path) in legacy_folders(sessions_root) {
        let cwd = match session_folder_cwd(&path, windows) {
            Ok(cwd) => cwd,
            Err(reason) => {
                state.report_skip_once(&path, format!("{}: {reason}", path.display()));
                continue;
            }
        };
        let normalized = normalize_cwd(&cwd, windows).into_owned();
        if !split_legacy_name(&name)
            .is_some_and(|(prefix, suffix)| is_legacy_name(prefix, suffix, &normalized))
        {
            state.report_skip_once(
                &path,
                format!(
                    "{}: folder name does not match its sessions' cwd {}",
                    path.display(),
                    cwd
                ),
            );
            continue;
        }
        cwd_by_folder_name.insert(name, cwd.clone());
        by_cwd
            .entry(normalized)
            .or_insert_with(|| (cwd, Vec::new()))
            .1
            .push(path);
    }
    for (normalized, (cwd, folders)) in &by_cwd {
        migrate_group(sessions_root, cwd, normalized, folders, windows, &mut state);
    }

    // Project-memory folders share the old slug with the sessions folder of
    // the same cwd; without one, the cwd is unknown and on-demand adoption
    // takes it when that cwd is resolved.
    if let Some(memory_root) = memory_projects_root {
        let mut memory_by_cwd: BTreeMap<String, (String, Vec<PathBuf>)> = BTreeMap::new();
        for (name, path) in legacy_folders(memory_root) {
            let Some(cwd) = cwd_by_folder_name.get(&name) else {
                state.report_skip_once(
                    &path,
                    format!(
                        "{}: no session folder names its cwd; left for on-demand adoption",
                        path.display()
                    ),
                );
                continue;
            };
            let normalized = normalize_cwd(cwd, windows).into_owned();
            memory_by_cwd
                .entry(normalized)
                .or_insert_with(|| (cwd.clone(), Vec::new()))
                .1
                .push(path);
        }
        for (normalized, (cwd, folders)) in &memory_by_cwd {
            migrate_group(memory_root, cwd, normalized, folders, windows, &mut state);
        }
    }
    if reported_changed {
        save_reported(data_root, &reported);
    }
    report
}

fn load_reported(data_root: &Path) -> BTreeSet<String> {
    std::fs::read_to_string(data_root.join(MIGRATION_REPORTED_NAME))
        .map(|text| {
            text.lines()
                .filter(|line| !line.trim().is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn save_reported(data_root: &Path, reported: &BTreeSet<String>) {
    let mut body = String::new();
    for key in reported {
        body.push_str(key);
        body.push('\n');
    }
    let _ = hrdr_llm::write_atomic(&data_root.join(MIGRATION_REPORTED_NAME), body.as_bytes());
}

fn migrate_group(
    root: &Path,
    cwd: &str,
    normalized: &str,
    folders: &[PathBuf],
    windows: bool,
    state: &mut SweepState<'_>,
) {
    let dest = project_dir_path_with(root, cwd, windows);
    match adopt_legacy_folders(&dest, folders, normalized) {
        Ok(leftover) => {
            for old in folders {
                if leftover.contains(old) {
                    // Merged as far as the merge goes, but an entry it does
                    // not copy (a symlink or other special file) keeps the
                    // source whole; reported once like any other folder the
                    // sweep can never finish.
                    state.report_skip_once(
                        old,
                        format!(
                            "{}: left in place: merge into {} skipped an entry that is not a plain file or folder",
                            old.display(),
                            dest.display()
                        ),
                    );
                } else if old.exists() {
                    state.report.skipped.push(format!(
                        "{}: left in place (could not be removed after merging into {})",
                        old.display(),
                        dest.display()
                    ));
                } else {
                    state.report.migrated.push((old.clone(), dest.clone()));
                }
            }
        }
        Err(error) => {
            for old in folders {
                state.report.skipped.push(format!(
                    "{}: move to {} failed: {error}",
                    old.display(),
                    dest.display()
                ));
            }
        }
    }
}

/// Old-scheme folders under `root`: directories with a `<flatten>-<16 hex>`
/// name and no `cwd` marker (a marked folder is new-format).
fn legacy_folders(root: &Path) -> Vec<(String, PathBuf)> {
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
        if split_legacy_name(name).is_none() {
            continue;
        }
        let path = entry.path();
        if path.join(CWD_MARKER_FILE).exists() {
            continue;
        }
        out.push((name.to_string(), path));
    }
    out.sort();
    out
}

/// The one cwd the session files in `dir` record, or why none could be read.
/// Dedupe compares the normalized cwd (`windows` style): the old slug
/// lowercased on Windows, so one folder can hold mixed-case spellings of one
/// directory, and the first spelling seen is kept.
fn session_folder_cwd(dir: &Path, windows: bool) -> Result<String, String> {
    let entries = std::fs::read_dir(dir).map_err(|error| format!("folder unreadable: {error}"))?;
    let mut cwds: Vec<(String, String)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with('.') || !(name.ends_with(".json") || name.ends_with(".json.zst")) {
            continue;
        }
        let path = entry.path();
        let Ok(text) = crate::session::read_session_file_text(&path, true) else {
            continue;
        };
        #[derive(serde::Deserialize)]
        struct CwdOnly {
            #[serde(default)]
            cwd: String,
        }
        let Ok(meta) = serde_json::from_str::<CwdOnly>(&text) else {
            continue;
        };
        let cwd = meta.cwd.trim().to_string();
        if cwd.is_empty() {
            continue;
        }
        let normalized = normalize_cwd(&cwd, windows).into_owned();
        if cwds.iter().any(|(_, seen)| *seen == normalized) {
            continue;
        }
        cwds.push((cwd, normalized));
    }
    match cwds.len() {
        0 => Err("no session file records a cwd".to_string()),
        1 => Ok(cwds.remove(0).0),
        _ => Err(format!(
            "session files record different cwds: {}",
            cwds.into_iter()
                .map(|(cwd, _)| cwd)
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::{
        legacy_flatten_prefix,
        old_flatten_prefix,
    };

    const CWD: &str = "/home/me/proj";

    fn write_session(path: &Path, cwd: &str, updated: u64) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            format!(r#"{{"version":2,"created":0,"updated":{updated},"cwd":"{cwd}"}}"#),
        )
        .unwrap();
    }

    fn fixture(tmp: &Path) -> (PathBuf, PathBuf) {
        let sessions = tmp.join("sessions");
        let memory = tmp.join("memory").join("projects");
        let old_sessions = sessions.join("home-me-proj-0123456789abcdef");
        let old_memory = memory.join("home-me-proj-0123456789abcdef");
        write_session(&old_sessions.join("s1.json"), CWD, 1);
        std::fs::create_dir_all(&old_memory).unwrap();
        std::fs::write(old_memory.join("note.md"), "remembered").unwrap();
        // A memory folder no session folder names: left for on-demand adoption.
        let orphan = memory.join("other-proj-fedcba9876543210");
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join("orphan.md"), "orphan").unwrap();
        (sessions, memory)
    }

    #[test]
    fn the_first_sweep_migrates_a_legacy_sessions_memory_pair_and_a_rerun_is_a_noop() {
        let tmp = tempfile::tempdir().unwrap();
        let (sessions, memory) = fixture(tmp.path());
        let lock = tmp.path().join(MIGRATION_LOCK_NAME);

        let first = migrate_legacy_project_dirs(&sessions, Some(&memory));
        assert!(!first.locked);
        assert_eq!(
            first.migrated,
            vec![
                (
                    sessions.join("home-me-proj-0123456789abcdef"),
                    sessions.join("-home-me-proj")
                ),
                (
                    memory.join("home-me-proj-0123456789abcdef"),
                    memory.join("-home-me-proj")
                ),
            ]
        );
        assert!(
            first
                .skipped
                .iter()
                .any(|line| line.contains("other-proj-fedcba9876543210")
                    && line.contains("on-demand adoption")),
            "{:?}",
            first.skipped
        );
        assert!(
            !sessions.join("home-me-proj-0123456789abcdef").exists(),
            "the old sessions folder is gone"
        );
        assert!(sessions.join("-home-me-proj/s1.json").is_file());
        assert_eq!(
            std::fs::read_to_string(sessions.join("-home-me-proj").join(CWD_MARKER_FILE)).unwrap(),
            CWD
        );
        assert!(memory.join("-home-me-proj/note.md").is_file());
        assert_eq!(
            std::fs::read_to_string(memory.join("-home-me-proj").join(CWD_MARKER_FILE)).unwrap(),
            CWD
        );
        assert!(
            memory.join("other-proj-fedcba9876543210").is_dir(),
            "the unattributable memory folder is left in place"
        );
        assert!(!lock.exists(), "the lock is released when the sweep ends");

        // Second run: the migrated folders carry a marker and the orphan was
        // already reported once, so nothing moves and nothing is reported.
        let second = migrate_legacy_project_dirs(&sessions, Some(&memory));
        assert!(!second.locked);
        assert!(second.migrated.is_empty(), "{:?}", second.migrated);
        assert!(
            second.skipped.is_empty(),
            "the orphan is reported once, not every launch: {:?}",
            second.skipped
        );
        assert!(tmp.path().join(MIGRATION_REPORTED_NAME).is_file());
        assert!(!lock.exists());
        assert!(sessions.join("-home-me-proj/s1.json").is_file());

        // A new orphan is reported on the next sweep, and only that one.
        let newer = memory.join("newer-proj-0011223344556677");
        std::fs::create_dir_all(&newer).unwrap();
        let third = migrate_legacy_project_dirs(&sessions, Some(&memory));
        assert_eq!(third.skipped.len(), 1, "{:?}", third.skipped);
        assert!(
            third.skipped[0].contains("newer-proj-0011223344556677"),
            "{:?}",
            third.skipped
        );
        let fourth = migrate_legacy_project_dirs(&sessions, Some(&memory));
        assert!(fourth.skipped.is_empty(), "{:?}", fourth.skipped);
    }

    /// A legacy folder that holds a symlink is merged but left whole; the sweep
    /// says why and reports it once, not on every launch.
    #[test]
    fn a_legacy_folder_with_a_symlink_is_reported_once_and_left_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let sessions = tmp.path().join("sessions");
        let digest = hrdr_llm::sha256_hex(CWD.as_bytes());
        let first = sessions.join(format!("home-me-proj-{}", &digest[..16]));
        let second = sessions.join("home-me-proj-0123456789abcdef");
        write_session(&first.join("s1.json"), CWD, 1);
        write_session(&second.join("s2.json"), CWD, 2);
        let target = tmp.path().join("outside.md");
        std::fs::write(&target, "outside").unwrap();
        if !hrdr_test_support::symlink_or_skip(&target, &second.join("link.md")) {
            return;
        }

        let first_report = migrate_legacy_project_dirs(&sessions, None);
        assert!(!first_report.locked);
        assert!(
            first_report.migrated.iter().any(|(old, _)| old == &first),
            "{:?}",
            first_report.migrated
        );
        assert!(
            first_report
                .skipped
                .iter()
                .any(|line| line.contains("home-me-proj-0123456789abcdef")
                    && line.contains("not a plain file or folder")),
            "{:?}",
            first_report.skipped
        );
        let plain = sessions.join("-home-me-proj");
        assert!(plain.join("s1.json").is_file());
        assert!(plain.join("s2.json").is_file(), "regular files merged");
        assert!(
            second.is_dir(),
            "the folder holding the symlink stays whole"
        );
        assert!(second.join("link.md").symlink_metadata().is_ok());
        assert_eq!(
            std::fs::read_to_string(tmp.path().join(MIGRATION_REPORTED_NAME)).unwrap(),
            format!("{}\n", second.display())
        );

        let second_report = migrate_legacy_project_dirs(&sessions, None);
        assert!(!second_report.locked);
        assert!(
            second_report.migrated.is_empty(),
            "{:?}",
            second_report.migrated
        );
        assert!(
            second_report.skipped.is_empty(),
            "reported once, not every launch: {:?}",
            second_report.skipped
        );
        assert!(second.is_dir());
    }

    #[test]
    fn a_second_start_while_the_lock_is_held_skips_the_sweep() {
        let tmp = tempfile::tempdir().unwrap();
        let (sessions, memory) = fixture(tmp.path());
        let held = acquire_migration_lock(tmp.path()).expect("first instance takes the lock");

        let other = migrate_legacy_project_dirs(&sessions, Some(&memory));
        assert!(other.locked, "a held lock makes the other start skip");
        assert!(other.notice_lines().is_empty(), "a skip is silent");
        assert!(
            sessions.join("home-me-proj-0123456789abcdef").is_dir(),
            "the locked-out start moved nothing"
        );
        assert!(memory.join("home-me-proj-0123456789abcdef").is_dir());

        // Once the holder drops the lock, a later start runs the sweep.
        drop(held);
        let later = migrate_legacy_project_dirs(&sessions, Some(&memory));
        assert!(!later.locked);
        assert_eq!(later.migrated.len(), 2);
        assert!(sessions.join("-home-me-proj/s1.json").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_sweep_releases_the_lock_and_a_later_start_retries() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let (sessions, memory) = fixture(tmp.path());
        let lock = tmp.path().join(MIGRATION_LOCK_NAME);
        // A read-only sessions root: the old folder can be listed, but moving
        // it fails part-way through the sweep.
        std::fs::set_permissions(&sessions, std::fs::Permissions::from_mode(0o500)).unwrap();
        let failed = migrate_legacy_project_dirs(&sessions, Some(&memory));
        std::fs::set_permissions(&sessions, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!failed.locked);
        assert!(
            failed
                .skipped
                .iter()
                .any(|line| line.contains("sessions")
                    && line.contains("home-me-proj-0123456789abcdef")),
            "{:?}",
            failed.skipped
        );
        assert!(sessions.join("home-me-proj-0123456789abcdef").is_dir());
        assert!(!lock.exists(), "the lock is released after a failed sweep");

        // A later start, with the obstruction gone, finishes the migration.
        let retried = migrate_legacy_project_dirs(&sessions, Some(&memory));
        assert!(!retried.locked);
        assert_eq!(
            retried
                .migrated
                .iter()
                .filter(|(old, _)| old.starts_with(&sessions))
                .count(),
            1,
            "{:?}",
            retried.migrated
        );
        assert!(sessions.join("-home-me-proj/s1.json").is_file());
        assert!(memory.join("-home-me-proj/note.md").is_file());
        assert!(!lock.exists());
    }

    #[test]
    fn the_sweep_merges_two_generations_of_the_same_folder_newer_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let sessions = tmp.path().join("sessions");
        let digest = hrdr_llm::sha256_hex(CWD.as_bytes());
        let verified = sessions.join(format!("home-me-proj-{}", &digest[..16]));
        let older = sessions.join("home-me-proj-0123456789abcdef");
        // Same name in both generations: the newer one wins.
        write_session(&verified.join("shared.json"), CWD, 20);
        write_session(&older.join("shared.json"), CWD, 10);
        write_session(&older.join("only-old.json"), CWD, 5);
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(older.join("shared.json"))
            .unwrap()
            .set_modified(past)
            .unwrap();

        let report = migrate_legacy_project_dirs(&sessions, None);
        assert!(!report.locked);
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        assert_eq!(report.migrated.len(), 2, "{:?}", report.migrated);
        let new = sessions.join("-home-me-proj");
        assert!(!verified.exists() && !older.exists());
        let shared = std::fs::read_to_string(new.join("shared.json")).unwrap();
        assert!(shared.contains("\"updated\":20"), "{shared}");
        assert!(new.join("only-old.json").is_file());
    }

    #[test]
    fn two_nearly_simultaneous_starts_migrate_each_folder_once_and_lose_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let sessions = tmp.path().join("sessions");
        let memory = tmp.path().join("memory").join("projects");
        let cwds = ["/home/me/one", "/home/me/two"];
        for (index, cwd) in cwds.iter().enumerate() {
            let slug = legacy_flatten_prefix(&normalize_cwd(cwd, cfg!(windows)));
            let suffix = format!("000000000000000{index}");
            let old_sessions = sessions.join(format!("{slug}-{suffix}"));
            write_session(&old_sessions.join("s.json"), cwd, 1);
            let old_memory = memory.join(format!("{slug}-{suffix}"));
            std::fs::create_dir_all(&old_memory).unwrap();
            std::fs::write(old_memory.join("m.md"), format!("memory for {cwd}")).unwrap();
        }
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let barrier = barrier.clone();
            let sessions = sessions.clone();
            let memory = memory.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                migrate_legacy_project_dirs(&sessions, Some(&memory))
            }));
        }
        let reports: Vec<LegacyMigrationReport> =
            handles.into_iter().map(|h| h.join().unwrap()).collect();
        // Both threads ran, but only the lock holder could migrate; the other
        // either skipped on the held lock or ran a second, empty sweep.
        let migrated: Vec<(PathBuf, PathBuf)> = reports
            .iter()
            .flat_map(|report| report.migrated.iter().cloned())
            .collect();
        assert_eq!(migrated.len(), 4, "{reports:?}");
        let mut olds: Vec<&PathBuf> = migrated.iter().map(|(old, _)| old).collect();
        olds.sort();
        olds.dedup();
        assert_eq!(olds.len(), 4, "each old folder is migrated exactly once");
        for (index, cwd) in cwds.iter().enumerate() {
            let slug = legacy_flatten_prefix(&normalize_cwd(cwd, cfg!(windows)));
            let plain = crate::paths::plain_cwd_slug_with(cwd, cfg!(windows));
            let new_sessions = sessions.join(&plain);
            assert!(new_sessions.join("s.json").is_file(), "{cwd}");
            assert_eq!(
                std::fs::read_to_string(new_sessions.join(CWD_MARKER_FILE)).unwrap(),
                *cwd
            );
            let new_memory = memory.join(&plain);
            assert_eq!(
                std::fs::read_to_string(new_memory.join("m.md")).unwrap(),
                format!("memory for {cwd}")
            );
            let suffix = format!("000000000000000{index}");
            assert!(!sessions.join(format!("{slug}-{suffix}")).exists());
            assert!(!memory.join(format!("{slug}-{suffix}")).exists());
        }
        assert!(!tmp.path().join(MIGRATION_LOCK_NAME).exists());
    }

    #[test]
    fn a_sessions_folder_whose_name_disagrees_with_its_cwd_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let sessions = tmp.path().join("sessions");
        // The old flatten prefix for this cwd is `home-me-proj`, not `other`.
        let stale = sessions.join("other-0123456789abcdef");
        write_session(&stale.join("s.json"), CWD, 1);
        let report = migrate_legacy_project_dirs(&sessions, None);
        assert!(!report.locked);
        assert!(report.migrated.is_empty());
        assert!(
            report
                .skipped
                .iter()
                .any(|line| line.contains("does not match its sessions' cwd")),
            "{:?}",
            report.skipped
        );
        assert!(stale.join("s.json").is_file());
    }

    #[test]
    fn the_lock_file_names_its_owner_and_is_removed_on_drop() {
        let tmp = tempfile::tempdir().unwrap();
        let lock_path = tmp.path().join(MIGRATION_LOCK_NAME);
        {
            let _lock = acquire_migration_lock(tmp.path()).expect("lock acquired");
            let content = std::fs::read_to_string(&lock_path).unwrap();
            assert!(
                content.starts_with(&std::process::id().to_string()),
                "{content}"
            );
        }
        assert!(!lock_path.exists(), "the lock is removed on release");
        // A held lock refuses a second acquire.
        let _held = acquire_migration_lock(tmp.path()).expect("lock re-acquired");
        assert!(acquire_migration_lock(tmp.path()).is_none());
    }

    #[test]
    fn one_windows_folder_with_two_spellings_of_one_cwd_is_migrated() {
        let tmp = tempfile::tempdir().unwrap();
        let sessions = tmp.path().join("sessions");
        // Windows slugs lowercase, so sessions saved under differently cased
        // spellings of one directory share an old folder.
        let first = r"C:\Users\Me\Proj";
        let second = r"c:\users\me\proj";
        let normalized = normalize_cwd(first, true).into_owned();
        let old = sessions.join(format!(
            "{}-0123456789abcdef",
            legacy_flatten_prefix(&normalized)
        ));
        std::fs::create_dir_all(&old).unwrap();
        for (file, cwd, updated) in [("a.json", first, 1), ("b.json", second, 2)] {
            std::fs::write(
                old.join(file),
                serde_json::json!({
                    "version": 2,
                    "created": 0,
                    "updated": updated,
                    "cwd": cwd,
                })
                .to_string(),
            )
            .unwrap();
        }
        let kept = session_folder_cwd(&old, true).unwrap();
        assert!(
            kept == first || kept == second,
            "the spellings normalize to one cwd: {kept}"
        );
        assert!(
            session_folder_cwd(&old, false)
                .unwrap_err()
                .contains("different cwds"),
            "Unix style keeps case, so the two spellings are different cwds there"
        );
    }

    #[test]
    fn a_long_cwd_legacy_folder_whose_old_name_was_truncated_is_migrated() {
        let tmp = tempfile::tempdir().unwrap();
        let sessions = tmp.path().join("sessions");
        let cwd = format!("/home/me/{}", "long-segment/".repeat(20));
        let normalized = normalize_cwd(&cwd, cfg!(windows)).into_owned();
        let prefix = legacy_flatten_prefix(&normalized);
        assert!(
            prefix.len() < crate::paths::CWD_SLUG_MAX_BYTES - crate::paths::CWD_SLUG_HASH_HEX_CHARS,
            "the old name was truncated: {} bytes",
            prefix.len()
        );
        let digest = hrdr_llm::sha256_hex(normalized.as_bytes());
        let suffix = &digest[..crate::paths::CWD_SLUG_HASH_HEX_CHARS];
        let old = sessions.join(format!("{prefix}-{suffix}"));
        write_session(&old.join("s.json"), &cwd, 1);
        let report = migrate_legacy_project_dirs(&sessions, None);
        assert!(!report.locked);
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        assert_eq!(report.migrated.len(), 1, "{:?}", report.migrated);
        let new = &report.migrated[0].1;
        assert!(!old.exists(), "the old folder is gone");
        assert!(new.join("s.json").is_file());
        assert_eq!(
            std::fs::read_to_string(new.join(CWD_MARKER_FILE)).unwrap(),
            cwd
        );
    }

    #[test]
    fn a_long_cwd_legacy_folder_named_before_the_length_cap_is_migrated() {
        let tmp = tempfile::tempdir().unwrap();
        let sessions = tmp.path().join("sessions");
        let cwd = format!("/home/me/{}", "long-segment/".repeat(9));
        let normalized = normalize_cwd(&cwd, cfg!(windows)).into_owned();
        let prefix = old_flatten_prefix(&normalized);
        assert_ne!(prefix, legacy_flatten_prefix(&normalized), "{prefix}");
        let old = sessions.join(format!("{prefix}-0123456789abcdef"));
        write_session(&old.join("s.json"), &cwd, 1);
        let report = migrate_legacy_project_dirs(&sessions, None);
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        assert_eq!(report.migrated.len(), 1, "{:?}", report.migrated);
        assert!(!old.exists(), "the old folder is gone");
        assert!(report.migrated[0].1.join("s.json").is_file());
    }

    #[test]
    fn a_sweep_before_any_hrdr_state_exists_creates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let data_root = tmp.path().join("missing");
        let sessions = data_root.join("sessions");
        let report = migrate_legacy_project_dirs(&sessions, None);
        assert!(report.locked, "no data root means nothing to sweep");
        assert!(report.notice_lines().is_empty());
        assert!(
            !data_root.exists(),
            "the sweep must not invent a data root to lock itself in"
        );
    }
}
