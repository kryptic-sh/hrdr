use std::io::Write;
use std::path::{
    Path,
    PathBuf,
};

use anyhow::Result;

use super::naming::sanitize_name;
use super::{
    SessionStore,
    session_id_from_path,
};

/// How long (in seconds) a reservation lock must exist before it may be
/// considered stale. A process that crashes after reserving an id but before
/// saving will leave a lock behind; this threshold prevents a permanent
/// deadlock while avoiding false reaping of a lock that a slow filesystem or
/// a concurrent process legitimately holds.
pub(crate) const STALE_LOCK_AGE_SECS: u64 = 60;

/// Where the session open-lock and id-reservation files record their owner's
/// process-lease creation time: after the pid and the timestamp.
pub(crate) const SESSION_LOCK_LEASE_FIELD: usize = 2;

/// Retry a coordinator-attested source lock while Windows drains a delete-pending
/// handle. The bounded window leaves room for delayed handle cleanup (including
/// security scanners) without turning an access failure into permission to claim
/// an unknown lock.
pub(crate) const OPEN_LOCK_ACQUIRE_ATTEMPTS: u32 = 600;

// ── Reservation guard ─────────────────────────────────────────────────────────

/// An owned reservation guard that prevents two processes from claiming the
/// same session id.
///
/// Holds an exclusive lock file (`.{id}.lock`) in the session directory. The
/// lock is released when the guard is dropped — either through normal cleanup
/// (the save completed) or on early return / error propagation (a crash or
/// failed save leaves no permanent lock).
///
/// Each lock file carries the owner's PID and a timestamp so that a stale lock
/// (an old or orphaned one) can be detected and reaped rather than blocking
/// the candidate forever.
#[derive(Debug)]
pub struct Reservation {
    lock_path: PathBuf,
    /// PID written into the lock file at acquire — the only identity that may
    /// release this lock.
    pid: u32,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // Remove the lock only if we still own it: a lock this process was
        // reaped from and another reclaimed must survive its original holder's
        // Drop (see `store_lock::remove_lock_file_if_owned` for the race).
        crate::store_lock::remove_lock_file_if_owned(&self.lock_path, self.pid);
    }
}

/// Atomically claim `cand` via `O_EXCL` lock file (after reaping any stale
/// lock for the same candidate).
fn try_reserve(dir: &Path, cand: &str) -> Result<Reservation, ()> {
    let lock_path = dir.join(format!(".{cand}.lock"));
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(f) => {
                // Write owner PID + creation timestamp into the lock so
                // a concurrent (or future) process can detect staleness.
                let mut content = format!("{} {}", std::process::id(), hrdr_tools::unix_now());
                // The owner's process lease, at `SESSION_LOCK_LEASE_FIELD`.
                if let Some(lease) = hrdr_tools::current_process_lease() {
                    content.push_str(&format!(" {}", lease.created));
                }
                let mut f = f;
                let _ = f.write_all(content.as_bytes());
                let _ = f.flush();
                drop(f);
                return Ok(Reservation {
                    lock_path,
                    pid: std::process::id(),
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if crate::store_lock::is_stale_lock(
                    &lock_path,
                    STALE_LOCK_AGE_SECS,
                    SESSION_LOCK_LEASE_FIELD,
                ) {
                    // Reap the stale lock and retry O_EXCL.
                    let _ = std::fs::remove_file(&lock_path);
                    continue;
                }
                return Err(());
            }
            Err(_) => return Err(()),
        }
    }
}

// ── Open lock (per-session ownership) ──────────────────────────────────────────

/// An owned guard proving this process has a session **open** for editing.
///
/// Only one hrdr instance may hold a given session open at a time: without it,
/// two windows resuming the same session both autosave, and the last write wins
/// — silently discarding the other window's turns. The guard holds an exclusive
/// lock file `.{id}.open.lock` in the session directory, released on drop
/// (a clean swap, `/new`, or process exit). A crash can't run `Drop`, so the
/// dead-PID lock it leaves behind is reaped on the next open (see
/// [`acquire_open_lock`]).
///
/// This is a **distinct** file from the brief `.{id}.lock` id-reservation that
/// [`unique_session_id`] takes and the [`Reservation`] guard releases: the
/// reservation's cleanup removes only `.{id}.lock`, so it never disturbs a live
/// open-lock, and the two mechanisms don't interfere.
#[derive(Debug)]
pub struct SessionLock {
    lock_path: PathBuf,
    session_id: String,
    backed: bool,
    /// PID written into the lock file at acquire — the only identity that may
    /// release this lock.
    pid: u32,
    /// Windows process creation time, when available. Together with `pid` this
    /// prevents a recycled PID from authorizing removal of a later holder's lock.
    created: Option<u64>,
}

impl SessionLock {
    /// Whether acquiring this lock created its on-disk open-lock file.
    pub fn is_backed(&self) -> bool {
        self.backed
    }

    /// Whether this guard belongs to exactly `id` after normalizing its file stem.
    pub fn guards(&self, id: &str) -> bool {
        self.session_id == sanitize_name(id)
    }

    /// Whether this guard owns the exact derived open-lock for `session_path`.
    pub fn guards_path(&self, session_path: &Path) -> bool {
        let id = session_id_from_path(session_path);
        let dir = session_path.parent();
        matches!((id, dir), (Some(id), Some(dir)) if self.lock_path == open_lock_path(dir, &id))
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        remove_open_lock_file_if_owned(&self.lock_path, self.pid, self.created);
    }
}

pub(crate) fn remove_open_lock_file_if_owned(lock_path: &Path, pid: u32, created: Option<u64>) {
    let owned = std::fs::read_to_string(lock_path)
        .ok()
        .and_then(|content| {
            let mut parts = content.split_whitespace();
            let lock_pid: u32 = parts.next()?.parse().ok()?;
            let _started: u64 = parts.next()?.parse().ok()?;
            let lock_created = parts.next().and_then(|value| value.parse().ok());
            Some(lock_pid == pid && lock_created == created)
        })
        .unwrap_or(false);
    if owned {
        let _ = std::fs::remove_file(lock_path);
    }
}

/// Write `PID TIMESTAMP [LEASE]` into a newly created lock file and return
/// `(pid, lease_created)` for ownership-checked release on drop.
pub(crate) fn write_leased_lock_content(f: &mut std::fs::File) -> (u32, Option<u64>) {
    let lease = hrdr_tools::current_process_lease();
    let pid = std::process::id();
    let content = match lease {
        Some(lease) => format!("{pid} {} {}", hrdr_tools::unix_now(), lease.created),
        None => format!("{pid} {}", hrdr_tools::unix_now()),
    };
    let _ = f.write_all(content.as_bytes());
    let _ = f.flush();
    (pid, lease.map(|lease| lease.created))
}

/// The session is already held open by a live process. Carries the owner's PID
/// and the unix timestamp it acquired the lock, so a caller can name it in a
/// clear refusal message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionBusy {
    pub pid: u32,
    pub started: u64,
}

/// The open-lock file for `id` inside `dir` — deliberately `.{id}.open.lock`,
/// separate from the `.{id}.lock` reservation.
fn open_lock_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!(".{}.open.lock", sanitize_name(id)))
}

/// One live [`SessionLock`] holder found in a working directory's session
/// folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveSessionLock {
    /// The session id whose open lock is held.
    pub session_id: String,
    /// The holding process id, when the lock file recorded one.
    pub pid: u32,
    /// Unix timestamp recorded when the lock was acquired.
    pub started: u64,
}

/// List the live open-lock holders for sessions under `cwd`, reaping locks
/// stale by the existing lease/PID rule and skipping holders whose process is
/// gone even when the lock is younger than `STALE_LOCK_AGE_SECS`.
pub fn list_live_session_locks(cwd: &str) -> Vec<LiveSessionLock> {
    list_live_session_locks_in(&SessionStore::at_default(), cwd)
}

/// [`list_live_session_locks`] in `store`'s layout.
pub fn list_live_session_locks_in(store: &SessionStore, cwd: &str) -> Vec<LiveSessionLock> {
    let dir = store.cwd_dir(cwd);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut holders = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(session_id) = name
            .strip_prefix('.')
            .and_then(|rest| rest.strip_suffix(".open.lock"))
        else {
            continue;
        };
        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            // The lock vanished between `read_dir` and this read: not a holder.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            // Any other read error keeps treating the lock conservatively.
            Err(_) => String::new(),
        };
        let busy = parse_open_lock_owner(&content);
        if crate::store_lock::is_stale_lock(&path, STALE_LOCK_AGE_SECS, SESSION_LOCK_LEASE_FIELD) {
            // Only an owner-pid-checked removal is safe; an unparseable stale
            // lock has no identity to check, so leave it and ignore it here.
            if busy.pid != 0 {
                crate::store_lock::remove_lock_file_if_owned(&path, busy.pid);
            }
            continue;
        }
        if busy.pid != 0 {
            let live = match read_lock_lease(&path) {
                Some(lease) => {
                    matches!(
                        hrdr_tools::process_lease_liveness(lease),
                        hrdr_tools::ProcessLiveness::Live | hrdr_tools::ProcessLiveness::Unknown
                    ) && hrdr_tools::process_alive(busy.pid)
                }
                None => hrdr_tools::process_alive(busy.pid),
            };
            if !live {
                continue;
            }
        }
        holders.push(LiveSessionLock {
            session_id: session_id.to_string(),
            pid: busy.pid,
            started: busy.started,
        });
    }
    holders.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    holders
}

fn read_lock_lease(path: &Path) -> Option<hrdr_tools::ProcessLease> {
    let content = std::fs::read_to_string(path).ok()?;
    let mut parts = content.split_whitespace();
    let pid = parts.next()?.parse::<u32>().ok()?;
    let _started = parts.next()?;
    let created = parts.next()?.parse::<u64>().ok()?;
    Some(hrdr_tools::ProcessLease { pid, created })
}

/// Parse the `PID TIMESTAMP` owner out of held open-lock content. Unparseable
/// content (e.g. one written by an older build) still counts as busy, just
/// with a zero owner — better to respect a lock we can't read than to steal it.
fn parse_open_lock_owner(content: &str) -> SessionBusy {
    let mut parts = content.split_whitespace();
    let pid = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let started = parts.next().and_then(|t| t.parse().ok()).unwrap_or(0);
    SessionBusy { pid, started }
}

fn read_open_lock_owner(path: &Path) -> SessionBusy {
    let content = std::fs::read_to_string(path).unwrap_or_default();
    parse_open_lock_owner(&content)
}

/// Acquire the per-session open-lock for `id` in `dir`.
///
/// `O_EXCL`-creates `.{id}.open.lock` and writes `PID TIMESTAMP` (the exact
/// format [`try_reserve`] uses). When the lock already exists this distinguishes
/// two cases via the staleness check:
///
/// * **stale** — the owner PID is gone (or the lock is older than
///   [`STALE_LOCK_AGE_SECS`] with no live owner): reap it and retry the create.
///   This is the dead-PID auto-cleanup, so a crashed instance never blocks the
///   session forever.
/// * **live** — a running owner: return [`SessionBusy`] with its PID + timestamp,
///   without touching the lock.
///
/// A create failure that is *not* `AlreadyExists` (an unwritable dir, say) can't
/// prove another owner, so rather than fabricate a `SessionBusy` or block the
/// user out of their own session it degrades to a best-effort guard whose file
/// was never created (its `Drop`'s `remove_file` is benign) — the same graceful
/// fallback [`unique_session_id`] takes.
/// Acquire the per-session open-lock for `id` in `dir`.
///
/// `allow_degraded` is reserved for a new session that has no existing snapshot.
/// Resuming an existing snapshot must never return an unbacked guard: a failure to
/// create its lock is indistinguishable from an ownership check that did not run.
fn acquire_open_lock_mode(
    dir: &Path,
    id: &str,
    allow_degraded: bool,
) -> Result<SessionLock, SessionBusy> {
    let lock_path = open_lock_path(dir, id);
    for _ in 0..OPEN_LOCK_ACQUIRE_ATTEMPTS {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(mut f) => {
                let (pid, created) = write_leased_lock_content(&mut f);
                drop(f);
                return Ok(SessionLock {
                    lock_path,
                    session_id: sanitize_name(id),
                    backed: true,
                    pid,
                    created,
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if crate::store_lock::is_stale_lock(
                    &lock_path,
                    STALE_LOCK_AGE_SECS,
                    SESSION_LOCK_LEASE_FIELD,
                ) {
                    // A dead abandoned lock: reap it and retry the O_EXCL create.
                    let _ = std::fs::remove_file(&lock_path);
                    continue;
                }
                return Err(read_open_lock_owner(&lock_path));
            }
            // New-session creation may retain the documented best-effort mode.
            // Existing sessions fail closed: an unbacked guard cannot prove exclusive
            // ownership, so report it as unavailable rather than loading the snapshot.
            Err(_) if allow_degraded => {
                return Ok(SessionLock {
                    lock_path,
                    session_id: sanitize_name(id),
                    backed: false,
                    pid: std::process::id(),
                    created: hrdr_tools::current_process_lease().map(|lease| lease.created),
                });
            }
            Err(_) => return Err(SessionBusy { pid: 0, started: 0 }),
        }
    }
    Err(SessionBusy { pid: 0, started: 0 })
}

/// Acquire the open-lock for an already-saved session. Lock creation failures are
/// refusals because returning an unbacked guard would permit concurrent writers.
pub(super) fn acquire_existing_open_lock(dir: &Path, id: &str) -> Result<SessionLock, SessionBusy> {
    acquire_open_lock_mode(dir, id, false)
}

/// Acquire the per-session lock while creating a new snapshot.
pub fn acquire_open_lock(dir: &Path, id: &str) -> Result<SessionLock, SessionBusy> {
    acquire_open_lock_mode(dir, id, true)
}

/// Acquire the open-lock for session `id` living under `cwd`'s directory.
pub fn acquire_session_lock(cwd: &str, id: &str) -> Result<SessionLock, SessionBusy> {
    acquire_session_lock_in(&SessionStore::at_default(), cwd, id)
}

/// Acquire the open-lock for session `id` living under `cwd`'s directory in
/// `store`'s layout.
pub fn acquire_session_lock_in(
    store: &SessionStore,
    cwd: &str,
    id: &str,
) -> Result<SessionLock, SessionBusy> {
    acquire_open_lock(&store.cwd_dir(cwd), id)
}

/// A collision-free file id (within `cwd`'s directory) derived from `name`:
/// the slug, then `slug-2`, `slug-3`, … if files already exist.
///
/// The id is **reserved atomically** via a hidden lock file created with
/// `O_EXCL` that carries the caller's PID and a timestamp, so two concurrent
/// processes in the same cwd never race on the existence check and mint the
/// same id. The returned [`Reservation`] guard releases the lock on drop (a
/// crash or error leaves no permanent lock behind).
///
/// A lock whose owner PID no longer exists (or that is older than
/// `STALE_LOCK_AGE_SECS`) is reaped automatically, so a crashed writer
/// does not block future sessions forever.
pub fn unique_session_id(cwd: &str, name: &str) -> (String, Reservation) {
    unique_session_id_in(&SessionStore::at_default(), cwd, name)
}

/// [`unique_session_id`] in `store`'s layout: the candidate is reserved inside
/// `cwd`'s directory under `store`'s root.
pub fn unique_session_id_in(store: &SessionStore, cwd: &str, name: &str) -> (String, Reservation) {
    let slug = sanitize_name(name);
    // Claim the folder through `hrdr_tools::claim_cwd_marker`; if the claim
    // fails (unwritable), fall back to the resolved path so the probe loop
    // still fails fast on its own checks.
    let dir = store
        .ensure_cwd_dir(cwd)
        .unwrap_or_else(|_| store.cwd_dir(cwd));

    // Fail fast: if the directory is unwritable, skip the 10k probe loop.
    let dir_ok = dir.is_dir();

    for i in 1..10_000 {
        if !dir_ok {
            break;
        }
        let cand = if i == 1 {
            slug.clone()
        } else {
            format!("{slug}-{i}")
        };
        let json_path = dir.join(format!("{cand}.json"));
        let zst_path = dir.join(format!("{cand}.json.zst"));

        match try_reserve(&dir, &cand) {
            Ok(res) => {
                // The session may have appeared before this reservation.
                // Check only after owning the lock — no TOCTOU race.  Both
                // plaintext and retention-compressed forms occupy the id.
                if json_path.exists() || zst_path.exists() {
                    drop(res); // releases the lock
                    continue;
                }
                return (cand, res);
            }
            Err(()) => continue,
        }
    }
    // Fallback: nanosecond timestamp (very unlikely to collide).
    let fallback = format!(
        "{slug}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    // Last resort. Bounded: an unwritable session dir makes `try_reserve`
    // fail on EVERY attempt, and an unbounded retry loop would hard-hang the
    // app inside what looks like a pure id-picking call. After the bounded
    // tries, return the id unreserved — a `Reservation` whose lock file was
    // never created (its `Drop`'s `remove_file` is benign). That degrades to
    // the pre-reservation race behavior instead of never returning; the save
    // itself will surface the real filesystem error to the user.
    for _ in 0..8 {
        if let Ok(res) = try_reserve(&dir, &fallback) {
            return (fallback, res);
        }
    }
    let lock_path = dir.join(format!(".{fallback}.lock"));
    (
        fallback,
        Reservation {
            lock_path,
            pid: std::process::id(),
        },
    )
}

#[cfg(test)]
mod tests;
