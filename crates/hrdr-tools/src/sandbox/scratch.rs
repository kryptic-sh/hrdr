//! The per-session scratch dir, and the sweep of dead processes' session dirs.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// A fresh, private per-agent scratch dir: `<temp_dir>/hrdr-scratch-<pid>-<8 hex
/// rand>`, created 0700. Each call makes a new directory, so a jailed agent can
/// own its scratch roots without sharing the process-wide session scratch.
///
/// Each call sweeps stale `hrdr-scratch-<pid>-*` siblings whose pid is no longer
/// alive ([`session_scratch_dir`] runs that once per process through its `OnceLock`).
/// That sweep *is* the teardown: there is deliberately no exit handler (a killed
/// process runs none anyway, and the OS tmp reaper is the backstop). Sweep
/// failures are ignored.
pub fn isolated_scratch_dir() -> PathBuf {
    let temp = std::env::temp_dir();
    let dir = temp.join(format!(
        "hrdr-scratch-{}-{}",
        std::process::id(),
        rand_hex8()
    ));
    sweep_stale_scratch(&temp, &dir);
    crate::ensure_private_dir(&dir);
    dir
}

/// The per-session scratch dir: `<temp_dir>/hrdr-scratch-<pid>-<8 hex rand>`,
/// created 0700 on first use, one per process (a session lives in one process;
/// sub-agents share the process, hence the shared scratch — by design).
pub fn session_scratch_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(isolated_scratch_dir).as_path()
}

/// Eight hex characters of randomness for a per-session directory name, so a
/// recycled pid cannot land on a directory somebody else created first.
pub(crate) fn rand_hex8() -> String {
    use rand::RngExt as _;
    let mut bytes = [0u8; 4];
    rand::rng().fill(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Remove `hrdr-scratch-<pid>-*` directories in `temp` whose pid is gone,
/// skipping `keep` (this process's own, freshly named). Best-effort: every
/// error is ignored.
fn sweep_stale_scratch(temp: &Path, keep: &Path) {
    for path in dead_pid_dirs(temp, "hrdr-scratch-", keep) {
        let _ = std::fs::remove_dir_all(&path);
    }
}

/// Remove `<prefix><pid>-*` session directories in `parent` whose pid is gone
/// **and** which have not been touched for a day, skipping `keep`.
///
/// The age condition is the difference from [`sweep_stale_scratch`], and it is
/// there for **resume**: a resumed session is by definition one whose process is
/// dead, and its restored context still carries "full output saved to <path>"
/// pointers into that session's output dir. Reaping on a dead pid alone would
/// delete exactly the files a resume is about to want. Scratch has no equivalent
/// problem — nothing points into it across a restart.
///
/// Best-effort: every error is ignored, and an unreadable mtime counts as recent
/// (keeping a directory is cheaper than deleting one somebody needs).
pub(crate) fn sweep_stale_session_dirs(parent: &Path, prefix: &str, keep: &Path) {
    const KEEP_FOR: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
    for path in dead_pid_dirs(parent, prefix, keep) {
        let stale = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .and_then(|t| t.elapsed().map_err(std::io::Error::other))
            .is_ok_and(|age| age > KEEP_FOR);
        if stale {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// Directories in `parent` named `<prefix><pid>-…` whose pid is no longer alive,
/// excluding `keep`. A pid [`crate::process_alive`] cannot rule out — another
/// user's process, say — is not ours to reap.
fn dead_pid_dirs(parent: &Path, prefix: &str, keep: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep {
            continue;
        }
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.strip_prefix(prefix))
            .and_then(|rest| rest.split('-').next())
            .and_then(|pid| pid.parse::<u32>().ok())
        else {
            continue;
        };
        if !crate::process_alive(pid) {
            out.push(path);
        }
    }
    out
}
