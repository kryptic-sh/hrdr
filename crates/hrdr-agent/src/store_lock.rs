//! Cross-process write lock for hrdr's on-disk stores.
//!
//! Three stores use it, for the same underlying reason — an atomic rename
//! protects *readers* but does not serialize *writers*:
//!
//! * The **credential store** (`auth.json`) is updated read-modify-write: read
//!   the whole store, change one entry, then atomically rename a temp over the
//!   target. Two processes can each read the same old store, add a different
//!   provider, and both rename; the second rename wins and the first process's
//!   new entry is lost.
//! * The **attachment blob store** (`sessions/<cwd-slug>/blobs/`) is garbage
//!   collected mark-and-sweep, while another process may be writing a blob and
//!   the session file that references it. Both sides take this lock — the writer
//!   across blob write + session write, the collector across mark + sweep — so
//!   the collector never observes the gap between the two.
//! * A **nurture watch** (`nurture/watches/<watch-id>.json`) is a saved spec and
//!   cursor store that only one poll or armed watcher may advance at a time, so
//!   two sessions cannot poll the same watch and double-emit its events.
//!
//! This module closes that gap with an advisory cross-process lock built on the
//! same zero-dependency `O_EXCL` reservation scheme the session store uses (see
//! `hrdr-agent`'s `session/lock.rs`). A writer takes the lock, *then* does the whole
//! read-modify-write, then drops the lock — so a concurrent writer waits for the
//! rename to land and re-reads the merged store instead of an older snapshot.
//!
//! ## Design
//!
//! * The lock is a sibling file, `<store>.lock`, created with `create_new(true)`
//!   (`O_EXCL`) so exactly one process can hold it. Its content is
//!   `PID TIMESTAMP` (space-separated), matching the session reservation format,
//!   so a concurrent process can judge staleness.
//! * [`StoreLock`] is an RAII guard: dropping it removes the lock file, on every
//!   exit path (normal return, `?`, panic) — but only if the file still carries
//!   this guard's PID, so a lock another process reaped and re-claimed is never
//!   deleted out from under its new owner. A crash between create and drop
//!   leaves the file behind, which the staleness check below reaps.
//! * **Staleness**: a lock whose owning PID is gone *and* whose timestamp is
//!   older than its [`StoreKind`]'s age is reaped and re-claimed. A lock whose
//!   content doesn't parse (an empty or truncated file) is aged by its mtime
//!   alone so it can never wedge the store forever. The age is per-kind because
//!   it is a property of the work done under the lock, not of this module — see
//!   [`StoreKind`].
//! * **Bounded retries**: acquisition spins with a short sleep up to
//!   [`LOCK_ACQUIRE_ATTEMPTS`] times (≈ a few seconds) **per holder** — the count
//!   restarts each time the lock changes hands, so a waiter queued behind many
//!   writers that are each making progress is not mistaken for one facing a
//!   stuck peer. [`LOCK_ACQUIRE_CEILING`] caps the whole wait. Either way it
//!   returns an error rather than blocking forever — an unwritable directory or a
//!   wedged peer surfaces cleanly instead of hanging.
//!
//! ## Policy (credential store)
//!
//! Same-key concurrent writers are **last-writer-wins**: two processes both
//! logging in to the *same* provider serialize on the lock, and whichever runs
//! its read-modify-write second overwrites the first's value for that key. That
//! is the intended behavior — the later login is the fresher credential.
//! *Different*-key concurrent writers both survive: the second writer re-reads
//! the store the first one wrote and merges its own key in.

use std::io::Write;
use std::path::{
    Path,
    PathBuf,
};
use std::time::Duration;

use anyhow::{
    Result,
    anyhow,
};
use hrdr_tools::process_alive;

/// [`StoreKind::SmallFileRewrite`]'s staleness age. A writer holds the lock for
/// one read-modify-write of a tiny file, so a lock much older than this almost
/// certainly belongs to a crashed process. Kept generous so a legitimately slow
/// filesystem doesn't get its lock stolen mid-write.
const SMALL_FILE_STALE_LOCK_AGE_SECS: u64 = 60;

/// A pessimistic write-throughput floor, for sizing how long a lock may honestly
/// be held. Not a disk's speed: it is what a congested network share or a synced
/// home directory degrades to, which is the case a staleness age has to survive
/// without stealing a live writer's lock.
const SLOW_FS_BYTES_PER_SEC: u64 = 1024 * 1024;

/// [`StoreKind::BlobStore`]'s staleness age, sized from the work a save does
/// under that lock rather than from a round figure.
///
/// `Session::save` holds it across `attachment_store::write_blobs` *and* the
/// atomic write of the session file, so both are budgeted at
/// [`SLOW_FS_BYTES_PER_SEC`]: the session file at
/// [`MAX_SESSION_FILE_BYTES`](crate::session::MAX_SESSION_FILE_BYTES) — the size
/// past which it can no longer be loaded, so the ceiling on the half that has
/// one — and the same allowance again for the blobs it names, which have no
/// ceiling this crate can state (each attachment is bounded by `hrdr_llm`'s
/// provider caps, their number by nothing).
const BLOB_STORE_STALE_LOCK_AGE_SECS: u64 =
    2 * crate::session::MAX_SESSION_FILE_BYTES / SLOW_FS_BYTES_PER_SEC;

/// [`StoreKind::NurtureWatch`]'s staleness age. A watch lock is held across a
/// one-shot poll (a few `gh` requests) or, for an armed watcher, a live
/// process; the PID liveness probe keeps a live holder's lock whatever its age,
/// so this only bounds how long a crashed poller's lock outlives it.
const NURTURE_WATCH_STALE_LOCK_AGE_SECS: u64 = 60;

/// How many times [`StoreLock::acquire`] retries a lock held by the **same**
/// holder before giving up. With [`LOCK_RETRY_DELAY`] this bounds the wait so an
/// unwritable directory (every attempt fails) or a wedged peer cannot hang a
/// login forever.
const LOCK_ACQUIRE_ATTEMPTS: u32 = 100;

/// The longest [`StoreLock::acquire`] waits in all, however often the lock
/// changes hands: a stream of other writers that never lets this one in must
/// still end in an error, not an unbounded wait.
const LOCK_ACQUIRE_CEILING: Duration = Duration::from_secs(60);

/// Distinguishes one acquisition from the next, including two by threads of one
/// process within the same second, so a waiter can tell that the lock changed
/// hands (see [`LOCK_ACQUIRE_ATTEMPTS`]).
static ACQUISITIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Delay between acquisition attempts. Together with [`LOCK_ACQUIRE_ATTEMPTS`]
/// it bounds the worst-case wait, which comfortably outlasts any honest
/// read-modify-write of a small credential file while still failing fast against
/// a truly stuck lock.
const LOCK_RETRY_DELAY: Duration = Duration::from_millis(50);

/// Which store a lock guards — and therefore how long its holder may honestly
/// hold it before a peer is entitled to call the lock abandoned.
///
/// **Every acquire names one, and there is deliberately no default.** The
/// staleness age is a property of the work done under the lock, so a parameter a
/// caller could leave out would hand the short age to a long-held lock in
/// silence — which is exactly the defect this replaced: a save writing megabytes
/// of attachments aged as if it were a credential file's read-modify-write.
///
/// **The age alone never reaps a live writer's lock.** [`process_alive`] answers
/// after it, on every platform: a lock whose owner is still running stays,
/// whatever its age. The age is what keeps a *recycled* pid — the dead owner's
/// number reused by some unrelated process — from being consulted too early, and
/// what bounds how long a crashed writer's lock blocks the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreKind {
    /// One read-modify-write of a small file — `auth.json`, `config.toml`: read
    /// the whole thing, change one key, rename a temp over it. Milliseconds.
    SmallFileRewrite,
    /// The attachment blob store. Held by a save across writing every new blob
    /// *and* the session file that names them, which is tens of megabytes once a
    /// conversation carries images or PDFs.
    BlobStore,
    /// One saved nurture watch's state (`watches/<watch-id>.json`). Held by the
    /// one-shot poll or armed watcher that owns the watch, so two sessions
    /// cannot poll the same spec and double-emit its events.
    NurtureWatch,
}

impl StoreKind {
    /// How old (seconds) a lock of this kind must be before a peer may reap it.
    const fn stale_age_secs(self) -> u64 {
        match self {
            Self::SmallFileRewrite => SMALL_FILE_STALE_LOCK_AGE_SECS,
            Self::BlobStore => BLOB_STORE_STALE_LOCK_AGE_SECS,
            Self::NurtureWatch => NURTURE_WATCH_STALE_LOCK_AGE_SECS,
        }
    }
}

/// The owner named in a lock file: its PID and the Unix time it was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockHolder {
    pub pid: u32,
    pub acquired_at: u64,
}

impl LockHolder {
    fn parse(content: &str) -> Option<Self> {
        let mut parts = content.split_whitespace();
        let pid = parts.next()?.parse().ok()?;
        let acquired_at = parts.next()?.parse().ok()?;
        Some(Self { pid, acquired_at })
    }
}

/// RAII cross-process write lock for one on-disk store.
///
/// Held for the duration of one read-modify-write. Dropping it releases the lock
/// (removes the lock file) on every exit path, so a failed or panicking write
/// never leaves a permanent lock behind — but only a lock this guard still
/// owns: if a concurrent process reaped ours as stale and re-claimed the path,
/// `Drop` leaves the new owner's lock alone. See the module docs for the full
/// design.
#[derive(Debug)]
pub struct StoreLock {
    lock_path: PathBuf,
    /// PID written into the lock file at acquire — the only identity that may
    /// release this lock.
    pid: u32,
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        // Release only a lock this guard still owns — see
        // `remove_lock_file_if_owned` for the reap/reclaim race that check is
        // there for.
        remove_lock_file_if_owned(&self.lock_path, self.pid);
    }
}

impl StoreLock {
    /// Acquire the write lock for the store at `store_path` — a file or a
    /// directory, whichever the store is — blocking (with a bounded retry loop)
    /// until it is free or [`LOCK_ACQUIRE_ATTEMPTS`] is exhausted.
    ///
    /// The lock itself is the sibling `<store_path>.lock`, so `store_path` need
    /// not exist; its parent directory must (the callers `create_dir_all` it
    /// before locking). Returns an error — never hangs — when the lock stays
    /// contended past the retry budget or the directory is unwritable.
    ///
    /// `kind` says what is done under the lock, which is what sets how long a
    /// peer must wait before reaping it — see [`StoreKind`].
    pub fn acquire(store_path: &Path, kind: StoreKind, unix_style_paths: bool) -> Result<Self> {
        let lock_path = hrdr_llm::sibling_with_suffix(store_path, ".lock");
        let stale_age_secs = kind.stale_age_secs();
        let started = std::time::Instant::now();
        // The holder seen at the last contended attempt, and how many attempts
        // it has held the lock through.
        let mut holder: Option<String> = None;
        let mut attempts = 0;
        while attempts < LOCK_ACQUIRE_ATTEMPTS && started.elapsed() < LOCK_ACQUIRE_CEILING {
            attempts += 1;
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
            {
                Ok(mut f) => {
                    // Record owner PID + creation time so a concurrent process
                    // can later judge this lock's staleness. Best-effort: even
                    // an empty lock file is reap-able (aged by mtime).
                    record_lock_owner(&mut f);
                    return Ok(StoreLock {
                        lock_path,
                        pid: std::process::id(),
                    });
                }
                // `AlreadyExists`: someone holds it.
                //
                // `PermissionDenied`, Windows only: a lock file in the "delete
                // pending" state — a concurrent holder's `Drop` is still removing
                // it while a handle lingers — rejects `CreateFile` with
                // ERROR_ACCESS_DENIED (os error 5) until the last handle closes.
                // That is transient contention, not a real permission fault, so
                // it is treated the same way. A genuinely unwritable directory
                // still terminates — via the timeout below rather than an
                // immediate error.
                Err(e)
                    if e.kind() == std::io::ErrorKind::AlreadyExists
                        || (cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied) =>
                {
                    // Reap it if stale and retry immediately; otherwise wait a
                    // beat and try again (bounded).
                    if is_stale_lock(&lock_path, stale_age_secs, STORE_LOCK_LEASE_FIELD) {
                        let _ = std::fs::remove_file(&lock_path);
                        continue;
                    }
                    // A different holder than last time means the previous one
                    // finished: the wait is progress through a queue, not a stuck
                    // peer, so this holder gets a fresh budget.
                    let current = std::fs::read_to_string(&lock_path).ok();
                    if current.is_some() && current != holder {
                        holder = current;
                        attempts = 0;
                    }
                    std::thread::sleep(LOCK_RETRY_DELAY);
                }
                Err(e) => {
                    // A non-contention error (e.g. an unwritable directory) will
                    // not fix itself by retrying — surface it right away.
                    return Err(anyhow!(
                        "acquiring lock {}: {e}",
                        hrdr_tools::display_path(&lock_path, unix_style_paths)
                    ));
                }
            }
        }
        Err(anyhow!(
            "timed out acquiring lock {} (held by another process?)",
            hrdr_tools::display_path(&lock_path, unix_style_paths)
        ))
    }

    /// Try once to take the lock, reaping a stale one, and refuse immediately
    /// when a live process holds it — naming that holder in the error.
    ///
    /// For callers whose contention is a user-visible refusal rather than a
    /// short wait: a nurture watch owned by another live session, where the
    /// tool must say whose lock it is instead of spinning out a retry budget.
    pub fn try_acquire(store_path: &Path, kind: StoreKind, unix_style_paths: bool) -> Result<Self> {
        let lock_path = hrdr_llm::sibling_with_suffix(store_path, ".lock");
        let stale_age_secs = kind.stale_age_secs();
        // Two passes: one to reap a stale lock, one to win the create that
        // follows. A second contention is a live holder that took it in between.
        for _ in 0..2 {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
            {
                Ok(mut f) => {
                    record_lock_owner(&mut f);
                    return Ok(StoreLock {
                        lock_path,
                        pid: std::process::id(),
                    });
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::AlreadyExists
                        || (cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied) =>
                {
                    if is_stale_lock(&lock_path, stale_age_secs, STORE_LOCK_LEASE_FIELD) {
                        let _ = std::fs::remove_file(&lock_path);
                        continue;
                    }
                    let shown = hrdr_tools::display_path(&lock_path, unix_style_paths);
                    let holder = std::fs::read_to_string(&lock_path)
                        .ok()
                        .and_then(|content| LockHolder::parse(&content));
                    return Err(anyhow!(match holder {
                        Some(holder) => format!(
                            "lock {shown} is held by live process {} (since {}); wait for that \
                             session to finish or stop its watcher",
                            holder.pid, holder.acquired_at
                        ),
                        None => format!("lock {shown} is held by another live process"),
                    }));
                }
                Err(e) => {
                    return Err(anyhow!(
                        "acquiring lock {}: {e}",
                        hrdr_tools::display_path(&lock_path, unix_style_paths)
                    ));
                }
            }
        }
        Err(anyhow!(
            "lock {} is held by another live process",
            hrdr_tools::display_path(&lock_path, unix_style_paths)
        ))
    }

    /// The owner recorded in `store_path`'s sibling lock file, if one exists —
    /// readable without taking the lock (for tests comparing recorded and live
    /// holders).
    #[cfg(test)]
    pub fn current_holder(store_path: &Path) -> Option<LockHolder> {
        let lock_path = hrdr_llm::sibling_with_suffix(store_path, ".lock");
        std::fs::read_to_string(lock_path)
            .ok()
            .and_then(|content| LockHolder::parse(&content))
    }

    /// The live owner recorded in `store_path`'s sibling lock file: `None` when
    /// no lock exists or its recorded owner is no longer running (stale).
    pub fn current_live_holder(store_path: &Path) -> Option<LockHolder> {
        let lock_path = hrdr_llm::sibling_with_suffix(store_path, ".lock");
        let content = std::fs::read_to_string(lock_path).ok()?;
        if holder_is_live(&content) {
            LockHolder::parse(&content)
        } else {
            None
        }
    }
}

/// Whether the owner recorded in a lock file is still running, using the same
/// PID + process-lease probe as [`is_stale_lock`].
fn holder_is_live(content: &str) -> bool {
    let Some(holder) = LockHolder::parse(content) else {
        return false;
    };
    let created = content
        .split_whitespace()
        .nth(STORE_LOCK_LEASE_FIELD)
        .and_then(|field| field.parse().ok());
    if let Some(created) = created {
        match hrdr_tools::process_lease_liveness(hrdr_tools::ProcessLease {
            pid: holder.pid,
            created,
        }) {
            hrdr_tools::ProcessLiveness::Live => return true,
            hrdr_tools::ProcessLiveness::Dead | hrdr_tools::ProcessLiveness::Replaced => {
                return false;
            }
            hrdr_tools::ProcessLiveness::Unknown => {}
        }
    }
    process_alive(holder.pid)
}

/// Write this process's identity into a freshly created lock file: PID, Unix
/// time, acquisition counter and — where the platform has one — the process
/// lease at [`STORE_LOCK_LEASE_FIELD`]. Best-effort: even an empty lock file is
/// reap-able (aged by mtime).
fn record_lock_owner(f: &mut std::fs::File) {
    let mut content = format!(
        "{} {} {}",
        std::process::id(),
        hrdr_tools::unix_now(),
        ACQUISITIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    if let Some(lease) = hrdr_tools::current_process_lease() {
        content.push_str(&format!(" {}", lease.created));
    }
    let _ = f.write_all(content.as_bytes());
    let _ = f.flush();
}

/// Where a [`StoreLock`] file records its owner's process-lease creation time:
/// after the pid, the timestamp and the acquisition counter.
const STORE_LOCK_LEASE_FIELD: usize = 3;

/// Whether the lock file at `path` is stale — owned by a dead process and older
/// than `stale_age_secs`, or unparseable and that old by mtime.
///
/// `lease_field` is the whitespace-separated field holding the owner's
/// [`hrdr_tools::ProcessLease`] creation time, for the lock formats that write
/// one. With it, an owner whose pid now belongs to a different process reads as
/// gone — without it a crashed holder's lock outlives it for as long as the
/// recycled pid stays alive, and every later acquire times out. A lock with no
/// lease (an older hrdr wrote it) or a lease that cannot be probed falls back to
/// the pid alone.
///
/// `stale_age_secs` comes from the holder's [`StoreKind`], since how long a lock
/// may honestly be held is decided by the work under it. The session store's
/// open-lock and id-reservation paths call this too (with their own
/// `STALE_LOCK_AGE_SECS`), so one predicate serves both lock schemes.
///
/// Parses `PID TIMESTAMP`; if the content doesn't parse (empty/truncated lock)
/// it falls back to the file's mtime so an unparseable lock can still be aged
/// out rather than wedging the store forever.
pub(crate) fn is_stale_lock(path: &Path, stale_age_secs: u64, lease_field: usize) -> bool {
    let Ok(content) = std::fs::read_to_string(path) else {
        // The lock vanished between the failed create and this read — treat it
        // as not-stale; the next acquire attempt will re-race the create.
        return false;
    };
    let mut parts = content.split_whitespace();
    let parsed: Option<(u32, u64)> = parts
        .next()
        .and_then(|p| p.parse().ok())
        .zip(parts.next().and_then(|t| t.parse().ok()));
    let Some((pid, ts)) = parsed else {
        // Unparseable owner: no PID to probe, so judge by mtime alone.
        let age = std::fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| m.elapsed().ok());
        return age.is_some_and(|a| a.as_secs() >= stale_age_secs);
    };
    let now = hrdr_tools::unix_now();
    // Not old enough yet — a live writer may legitimately hold it.
    if now < ts || now.saturating_sub(ts) < stale_age_secs {
        return false;
    }
    // Old enough: reap only if the owning process is really gone.
    let created = content
        .split_whitespace()
        .nth(lease_field)
        .and_then(|field| field.parse().ok());
    if let Some(created) = created {
        match hrdr_tools::process_lease_liveness(hrdr_tools::ProcessLease { pid, created }) {
            hrdr_tools::ProcessLiveness::Dead | hrdr_tools::ProcessLiveness::Replaced => {
                return true;
            }
            hrdr_tools::ProcessLiveness::Live => return false,
            hrdr_tools::ProcessLiveness::Unknown => {}
        }
    }
    !process_alive(pid)
}

/// Remove the lock file at `lock_path` — but only if it still names `pid` as
/// its owner.
///
/// Deleting by path alone is the race: a holder that was reaped as stale (its
/// pid misjudged — recycled, or unreadable) has its lock reclaimed by a second
/// process, and the original holder's `Drop` then deletes the *new* holder's lock
/// mid-write — the lost-update these locks exist to prevent. A lock we cannot parse to
/// `pid`, or that no longer exists, needs no removal.
pub(crate) fn remove_lock_file_if_owned(lock_path: &Path, pid: u32) {
    let owned = match std::fs::read_to_string(lock_path) {
        Ok(content) => {
            content
                .split_whitespace()
                .next()
                .and_then(|p| p.parse::<u32>().ok())
                == Some(pid)
        }
        // No lock to read — already removed or never reclaimed — nothing to do.
        Err(_) => false,
    };
    if owned {
        let _ = std::fs::remove_file(lock_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_mutation_path_style_lock_immediate_failure() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("missing").join("config.toml");
        let lock = hrdr_llm::sibling_with_suffix(&store, ".lock");
        let reason = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock)
            .unwrap_err()
            .to_string();
        for style in [true, false] {
            let err = StoreLock::acquire(&store, StoreKind::SmallFileRewrite, style).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "acquiring lock {}: {reason}",
                    hrdr_tools::display_path(&lock, style)
                )
            );
            assert!(!lock.exists());
        }
    }

    /// A waiter behind a queue of holders, each finishing in turn, outlasts one
    /// holder's budget without timing out: the budget measures how long a single
    /// holder keeps the lock, not how long the queue takes. Sixteen writers to
    /// `auth.json` on a cold Windows filesystem took over five seconds in all,
    /// and the last one used to time out behind the fifteen that were working.
    #[test]
    fn a_lock_that_changes_hands_does_not_time_out_its_waiter() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("auth.json");
        let lock = hrdr_llm::sibling_with_suffix(&store, ".lock");
        let budget = LOCK_RETRY_DELAY * LOCK_ACQUIRE_ATTEMPTS;
        // Holders are this (live) process, so neither is ever reaped as stale.
        let holder = |token: &str| {
            std::fs::write(
                &lock,
                format!("{} {} {token}", std::process::id(), hrdr_tools::unix_now()),
            )
            .unwrap();
        };
        holder("first");
        let waiter = {
            let store = store.clone();
            std::thread::spawn(move || {
                let started = std::time::Instant::now();
                let acquired = StoreLock::acquire(&store, StoreKind::SmallFileRewrite, false);
                (acquired.map(drop), started.elapsed())
            })
        };
        // Each holder keeps the lock for most of a budget; together they keep
        // the waiter out well past one.
        std::thread::sleep(budget * 3 / 5);
        holder("second");
        std::thread::sleep(budget * 3 / 5);
        std::fs::remove_file(&lock).unwrap();

        let (acquired, waited) = waiter.join().unwrap();
        acquired.expect("the waiter gets the lock once the queue clears");
        assert!(
            waited > budget,
            "the test kept it out past one budget: {waited:?}"
        );
    }

    #[test]
    fn config_mutation_path_style_lock_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("config.toml");
        let lock = hrdr_llm::sibling_with_suffix(&store, ".lock");
        let held = StoreLock::acquire(&store, StoreKind::SmallFileRewrite, false).unwrap();
        let original = std::fs::read(&lock).unwrap();
        for style in [true, false] {
            let err = StoreLock::acquire(&store, StoreKind::SmallFileRewrite, style).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "timed out acquiring lock {} (held by another process?)",
                    hrdr_tools::display_path(&lock, style)
                )
            );
            assert_eq!(std::fs::read(&lock).unwrap(), original);
        }
        drop(held);
        assert!(!lock.exists());
    }

    #[test]
    fn lock_path_is_sibling_with_lock_suffix() {
        let p = Path::new("/some/dir/auth.json");
        assert_eq!(
            hrdr_llm::sibling_with_suffix(p, ".lock"),
            PathBuf::from("/some/dir/auth.json.lock")
        );
        let p = Path::new("/x/config.toml");
        assert_eq!(
            hrdr_llm::sibling_with_suffix(p, ".lock"),
            PathBuf::from("/x/config.toml.lock")
        );
    }

    #[test]
    fn acquire_creates_and_drop_removes_the_lock_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("auth.json");
        let lock = dir.path().join("auth.json.lock");
        {
            let _guard = StoreLock::acquire(&store, StoreKind::SmallFileRewrite, false).unwrap();
            assert!(lock.exists(), "lock file exists while held");
        }
        assert!(!lock.exists(), "lock file removed on drop");
    }

    #[test]
    fn drop_leaves_a_reclaimed_lock_alone() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("auth.json");
        let lock = dir.path().join("auth.json.lock");
        let guard = StoreLock::acquire(&store, StoreKind::SmallFileRewrite, false).unwrap();
        // A concurrent process reaped our lock as stale (Windows has no
        // liveness probe, so every pid reads as dead past the staleness age)
        // and re-claimed the path with its own pid.
        std::fs::write(&lock, format!("{} {}", 999_999, hrdr_tools::unix_now())).unwrap();
        drop(guard);
        assert!(
            lock.exists(),
            "the old owner's drop must not delete the new owner's lock"
        );
    }

    /// `try_acquire` refuses a live holder at once, naming it, and still reaps
    /// a dead holder's stale lock. A live process's lock is never reaped on age
    /// alone, however old — the PID check is what decides staleness.
    #[test]
    fn try_acquire_names_the_live_holder_and_reaps_a_stale_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("watch.json");
        let lock = dir.path().join("watch.json.lock");
        let old = hrdr_tools::unix_now().saturating_sub(NURTURE_WATCH_STALE_LOCK_AGE_SECS + 60);

        let held = format!("{} {} 0", std::process::id(), hrdr_tools::unix_now());
        std::fs::write(&lock, &held).unwrap();
        let err = StoreLock::try_acquire(&store, StoreKind::NurtureWatch, false)
            .expect_err("a live holder keeps the lock")
            .to_string();
        assert!(
            err.contains(&format!("held by live process {}", std::process::id())),
            "{err}"
        );
        assert_eq!(
            std::fs::read_to_string(&lock).unwrap(),
            held,
            "the refused acquirer leaves the holder's lock alone"
        );
        assert_eq!(
            StoreLock::current_holder(&store).map(|holder| holder.pid),
            Some(std::process::id())
        );

        // Age alone does not make a live process's lock stale either.
        std::fs::write(&lock, format!("{} {old} 0", std::process::id())).unwrap();
        let err = StoreLock::try_acquire(&store, StoreKind::NurtureWatch, false)
            .expect_err("a live holder is not reaped by age")
            .to_string();
        assert!(err.contains("held by live process"), "{err}");

        // A dead owner's old lock is reaped and re-claimed; before the reap it
        // is a recorded holder, but not a live one.
        std::fs::write(&lock, format!("4294967294 {old}")).unwrap();
        assert!(
            StoreLock::current_holder(&store).is_some(),
            "the dead holder is still recorded on disk"
        );
        assert!(
            StoreLock::current_live_holder(&store).is_none(),
            "a dead owner is not a live holder"
        );
        let guard = StoreLock::try_acquire(&store, StoreKind::NurtureWatch, false)
            .expect("a dead holder's stale lock is reaped");
        assert_eq!(
            StoreLock::current_holder(&store).map(|holder| holder.pid),
            Some(std::process::id())
        );
        drop(guard);
        assert!(!lock.exists(), "drop releases the re-claimed lock");
        assert!(StoreLock::current_holder(&store).is_none());
    }

    /// `StoreKind::NurtureWatch` has its own staleness window and the lease is
    /// recorded where the staleness check reads it.
    #[test]
    fn nurture_watch_locks_record_the_owner_lease() {
        let Some(lease) = hrdr_tools::current_process_lease() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("watch.json");
        let _guard = StoreLock::try_acquire(&store, StoreKind::NurtureWatch, false).unwrap();
        let content = std::fs::read_to_string(dir.path().join("watch.json.lock")).unwrap();
        assert_eq!(
            content.split_whitespace().nth(STORE_LOCK_LEASE_FIELD),
            Some(lease.created.to_string().as_str()),
            "{content}"
        );
    }

    #[test]
    fn second_acquire_while_held_times_out_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("auth.json");
        let _held = StoreLock::acquire(&store, StoreKind::SmallFileRewrite, false).unwrap();
        // A live (this process) lock is never stale, so a second acquire runs
        // out its retry budget and errors instead of hanging or corrupting.
        let err = StoreLock::acquire(&store, StoreKind::SmallFileRewrite, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("timed out acquiring"), "{err}");
    }

    #[test]
    fn stale_lock_with_dead_pid_is_reaped() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("auth.json");
        let lock = dir.path().join("auth.json.lock");
        // A dead PID with an old timestamp: PID 4294967294 is effectively never
        // a live process, and the timestamp is well past the staleness window.
        let old = hrdr_tools::unix_now().saturating_sub(SMALL_FILE_STALE_LOCK_AGE_SECS + 60);
        std::fs::write(&lock, format!("4294967294 {old}")).unwrap();
        // Acquire must reap the stale lock and succeed on the first pass.
        let _guard = StoreLock::acquire(&store, StoreKind::SmallFileRewrite, false).unwrap();
        assert!(lock.exists(), "our fresh lock replaced the stale one");
    }

    #[test]
    fn unparseable_old_lock_is_reaped_by_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("auth.json");
        let lock = dir.path().join("auth.json.lock");
        // An empty/garbage lock file (e.g. a truncated write) with no PID.
        std::fs::write(&lock, b"").unwrap();
        // Backdate its mtime past the staleness window so it ages out.
        let old =
            std::time::SystemTime::now() - Duration::from_secs(SMALL_FILE_STALE_LOCK_AGE_SECS + 60);
        std::fs::set_times(&lock, std::fs::FileTimes::new().set_modified(old)).unwrap();
        let _guard = StoreLock::acquire(&store, StoreKind::SmallFileRewrite, false).unwrap();
        assert!(lock.exists());
    }

    #[test]
    fn fresh_unparseable_lock_is_not_reaped() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("auth.json");
        let lock = dir.path().join("auth.json.lock");
        // A just-written garbage lock (fresh mtime) must NOT be treated as
        // stale — a live writer may be mid-write with a slow flush.
        std::fs::write(&lock, b"garbage-no-pid").unwrap();
        let err = StoreLock::acquire(&store, StoreKind::SmallFileRewrite, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("timed out acquiring"), "{err}");
    }

    /// **The blob store's lock outlives a credential file's.** A save holds it
    /// across writing attachment blobs *and* the session file, so it must not be
    /// reapable at the age that suits a read-modify-write of `auth.json` — which
    /// is the whole reason the age hangs off [`StoreKind`] rather than the
    /// module.
    ///
    /// Against [`is_stale_lock`] rather than [`StoreLock::acquire`]: the
    /// judgement is what is under test, and proving the negative half through
    /// `acquire` would spend its whole retry budget doing it.
    #[test]
    fn a_blob_store_lock_outlives_a_small_file_lock() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("blobs.lock");
        // An age between the two windows, so each kind must answer differently.
        let between = SMALL_FILE_STALE_LOCK_AGE_SECS + 1;
        assert!(
            between < BLOB_STORE_STALE_LOCK_AGE_SECS,
            "the blob store's window is the longer one, or this test proves nothing"
        );
        // A dead owner (pid 4294967294 is effectively never a live process), so
        // age is the only thing left to decide it.
        let ts = hrdr_tools::unix_now().saturating_sub(between);
        std::fs::write(&lock, format!("4294967294 {ts}")).unwrap();

        assert!(
            is_stale_lock(
                &lock,
                StoreKind::SmallFileRewrite.stale_age_secs(),
                STORE_LOCK_LEASE_FIELD
            ),
            "a credential lock this old is abandoned"
        );
        assert!(
            !is_stale_lock(
                &lock,
                StoreKind::BlobStore.stale_age_secs(),
                STORE_LOCK_LEASE_FIELD
            ),
            "the same age is a save still writing its blobs"
        );
    }

    /// A crashed holder whose pid now belongs to another live process: the pid
    /// alone says "alive", so without the lease its lock blocks the store until
    /// someone deletes it by hand. Simulated with this process's own pid — alive
    /// for certain — and a creation time it does not have.
    #[test]
    fn a_lock_whose_pid_was_recycled_is_stale() {
        let Some(lease) = hrdr_tools::current_process_lease() else {
            // No lease on this platform: the pid is all there is to go on.
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("auth.json.lock");
        let ts = hrdr_tools::unix_now().saturating_sub(SMALL_FILE_STALE_LOCK_AGE_SECS + 60);
        let age = StoreKind::SmallFileRewrite.stale_age_secs();

        std::fs::write(
            &lock,
            format!("{} {ts} 0 {}", lease.pid, lease.created.wrapping_add(1)),
        )
        .unwrap();
        assert!(
            is_stale_lock(&lock, age, STORE_LOCK_LEASE_FIELD),
            "the pid is alive, but not as the process that took the lock"
        );

        std::fs::write(&lock, format!("{} {ts} 0 {}", lease.pid, lease.created)).unwrap();
        assert!(
            !is_stale_lock(&lock, age, STORE_LOCK_LEASE_FIELD),
            "the holder itself is alive, however old its lock"
        );

        std::fs::write(&lock, format!("{} {ts} 0", lease.pid)).unwrap();
        assert!(
            !is_stale_lock(&lock, age, STORE_LOCK_LEASE_FIELD),
            "a lock with no lease falls back to the pid, which is alive"
        );
    }

    /// Every lock format hrdr writes carries the owner's lease at the field its
    /// staleness check reads — a lease written anywhere else is never consulted.
    #[test]
    fn store_locks_record_the_owner_lease_where_it_is_read() {
        let Some(lease) = hrdr_tools::current_process_lease() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("auth.json");
        let _guard = StoreLock::acquire(&store, StoreKind::SmallFileRewrite, false).unwrap();
        let content = std::fs::read_to_string(dir.path().join("auth.json.lock")).unwrap();
        assert_eq!(
            content.split_whitespace().nth(STORE_LOCK_LEASE_FIELD),
            Some(lease.created.to_string().as_str()),
            "{content}"
        );
    }

    // ── the lock between two real processes ───────────────────────────────
    //
    // Every test above holds the guard from a thread of one process, where a
    // plain `Mutex` would behave identically — so none of them exercises what
    // `O_EXCL` actually promises. These two re-execute this very test binary
    // (`current_exe`) with libtest's own arguments, pointing it at the
    // `#[ignore]`d child test below. No new dependency, and no second binary to
    // build.

    /// Directory the re-executed child takes its lock in. Set only by
    /// [`LockHolder::spawn`]; absent in an ordinary run, which is what makes the
    /// child test a no-op rather than a hang for anyone running
    /// `cargo test -- --ignored`.
    const CHILD_DIR_ENV: &str = "HRDR_TEST_STORE_LOCK_DIR";
    /// Set when the child should leave its lock behind instead of releasing it.
    const CHILD_CRASH_ENV: &str = "HRDR_TEST_STORE_LOCK_CRASH";
    /// libtest path of the child test, as [`LockHolder::spawn`] asks for it. A
    /// rename that misses this makes the child run no test at all — which shows
    /// up as the ready file never appearing, not as a pass.
    const CHILD_TEST_PATH: &str = "store_lock::tests::child_process_holds_the_lock";
    /// The store both sides lock, inside the shared directory.
    const CHILD_STORE_NAME: &str = "auth.json";

    /// How long the parent waits for the child to signal, and to exit. Generous
    /// enough for a cold process spawn on a loaded runner, and bounded so a
    /// child that never starts fails the test instead of hanging the suite.
    const CHILD_TIMEOUT: Duration = Duration::from_secs(30);
    /// How long the child holds the lock waiting to be released — bounded for
    /// the mirror-image reason: a parent that died must not leave a process
    /// behind sitting on a lock.
    const CHILD_HOLD_TIMEOUT: Duration = Duration::from_secs(60);
    /// Gap between polls of a signal file.
    const SIGNAL_POLL_INTERVAL: Duration = Duration::from_millis(20);

    /// The child creates this once it *holds* the lock — a signal the parent can
    /// poll for, rather than a guessed sleep that is either flaky or slow.
    fn ready_file(dir: &Path) -> PathBuf {
        dir.join("child-holds-the-lock")
    }

    /// The parent creates this to tell the child to let go.
    fn release_file(dir: &Path) -> PathBuf {
        dir.join("child-may-let-go")
    }

    /// Wait for `path` to appear, up to `limit`; whether it did.
    fn wait_for_file(path: &Path, limit: Duration) -> bool {
        let started = std::time::Instant::now();
        while started.elapsed() < limit {
            if path.exists() {
                return true;
            }
            std::thread::sleep(SIGNAL_POLL_INTERVAL);
        }
        path.exists()
    }

    /// The pid the lock file at `path` names as its owner.
    fn lock_owner_pid(path: &Path) -> u32 {
        std::fs::read_to_string(path)
            .expect("the lock file is readable")
            .split_whitespace()
            .next()
            .and_then(|p| p.parse().ok())
            .expect("the lock file names its owner")
    }

    /// A second process holding the lock: this test binary, re-executed.
    ///
    /// `Drop` kills and reaps it on **every** exit path, the assertion-failure
    /// path included — a red test must not leave a process behind still holding
    /// a lock.
    struct LockHolder(std::process::Child);

    impl LockHolder {
        /// Start the holder. `crash` makes it exit without releasing.
        fn spawn(dir: &Path, crash: bool) -> Self {
            let exe = std::env::current_exe().expect("the test binary knows its own path");
            let mut cmd = std::process::Command::new(exe);
            // libtest's own arguments: run exactly the ignored child test and
            // nothing else. `--exact` so no sibling is swept in by a prefix
            // match, `--ignored` because that is the only list it appears on.
            cmd.args(["--exact", "--ignored", "--test-threads=1", CHILD_TEST_PATH])
                .env(CHILD_DIR_ENV, dir)
                // libtest's progress output is not this test's business; stderr
                // is left inherited so a panicking child says why.
                .stdout(std::process::Stdio::null());
            if crash {
                cmd.env(CHILD_CRASH_ENV, "1");
            }
            Self(cmd.spawn().expect("the test binary re-executes"))
        }

        fn pid(&self) -> u32 {
            self.0.id()
        }

        /// Wait for the child to exit, up to `limit`; whether it did. Bounded
        /// rather than `wait()`, so a wedged child is a failed assertion.
        fn wait_for_exit(&mut self, limit: Duration) -> bool {
            let started = std::time::Instant::now();
            while started.elapsed() < limit {
                match self.0.try_wait() {
                    Ok(Some(_)) => return true,
                    Ok(None) => std::thread::sleep(SIGNAL_POLL_INTERVAL),
                    Err(_) => return false,
                }
            }
            matches!(self.0.try_wait(), Ok(Some(_)))
        }
    }

    impl Drop for LockHolder {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// **A lock one process holds cannot be taken by another** — and is released
    /// to it once that process is gone.
    #[test]
    fn a_second_process_cannot_take_a_held_lock() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join(CHILD_STORE_NAME);
        let lock = hrdr_llm::sibling_with_suffix(&store, ".lock");

        let mut child = LockHolder::spawn(dir.path(), false);
        assert!(
            wait_for_file(&ready_file(dir.path()), CHILD_TIMEOUT),
            "the child process took the lock and said so"
        );
        assert_eq!(
            lock_owner_pid(&lock),
            child.pid(),
            "the lock on disk belongs to the other process"
        );
        // The only place the probe meets a real, live, foreign process.
        assert!(
            process_alive(child.pid()),
            "its owner is alive, so the lock is not stale however this test is timed"
        );

        let err = StoreLock::acquire(&store, StoreKind::SmallFileRewrite, false)
            .expect_err("a lock another process holds cannot be taken")
            .to_string();
        assert!(err.contains("timed out acquiring"), "{err}");

        // Let it go, and wait for the process to really be gone — its guard's
        // `Drop` runs on the way out.
        std::fs::write(release_file(dir.path()), b"").unwrap();
        assert!(
            child.wait_for_exit(CHILD_TIMEOUT),
            "the child exited once released"
        );
        assert!(
            !lock.exists(),
            "the holder's Drop released it across the process boundary"
        );
        StoreLock::acquire(&store, StoreKind::SmallFileRewrite, false)
            .expect("the lock is free once its holder is gone");
    }

    /// A holder that **died without releasing** — the one case an in-process
    /// test cannot reach, because it can only invent a pid that was never
    /// running. The child takes the lock and leaves through
    /// `std::process::exit`, which runs no destructors, so what it leaves behind
    /// is a real lock file naming a real pid that is really gone.
    #[test]
    fn a_dead_holders_lock_is_reaped_by_the_next_process() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join(CHILD_STORE_NAME);
        let lock = hrdr_llm::sibling_with_suffix(&store, ".lock");

        let mut child = LockHolder::spawn(dir.path(), true);
        assert!(
            wait_for_file(&ready_file(dir.path()), CHILD_TIMEOUT),
            "the child process took the lock and said so"
        );
        let dead_pid = child.pid();
        assert!(
            child.wait_for_exit(CHILD_TIMEOUT),
            "the child left without releasing"
        );
        assert!(lock.exists(), "it left its lock behind, as a crash does");
        assert_eq!(lock_owner_pid(&lock), dead_pid, "still naming its owner");
        assert!(!process_alive(dead_pid), "whose process is really gone");

        // Staleness is age AND death; only the death half needs a second
        // process. Backdate the timestamp in place — keeping the dead pid the
        // child really had — rather than put a minute of sleeping in the suite.
        let old = hrdr_tools::unix_now().saturating_sub(SMALL_FILE_STALE_LOCK_AGE_SECS + 60);
        std::fs::write(&lock, format!("{dead_pid} {old}")).unwrap();

        let _ours = StoreLock::acquire(&store, StoreKind::SmallFileRewrite, false)
            .expect("a dead holder's lock is reaped rather than waited on forever");
        assert_eq!(
            lock_owner_pid(&lock),
            std::process::id(),
            "and re-claimed by the process that reaped it"
        );
    }

    /// Not a test of its own: the second process the two above drive.
    ///
    /// `#[ignore]`d so an ordinary run never picks it up, and a no-op without
    /// [`CHILD_DIR_ENV`] so even `cargo test -- --ignored` cannot hang on it.
    #[test]
    #[ignore = "re-executed as a child process by the cross-process lock tests"]
    fn child_process_holds_the_lock() {
        let Some(dir) = std::env::var_os(CHILD_DIR_ENV) else {
            return;
        };
        let dir = PathBuf::from(dir);
        let guard = StoreLock::acquire(
            &dir.join(CHILD_STORE_NAME),
            StoreKind::SmallFileRewrite,
            false,
        )
        .expect("the child takes a free lock");
        std::fs::write(ready_file(&dir), std::process::id().to_string())
            .expect("the child can signal that it holds the lock");
        if std::env::var_os(CHILD_CRASH_ENV).is_some() {
            // `exit` runs no destructors, so the guard never releases: what a
            // killed process leaves behind, without killing anything.
            std::process::exit(0);
        }
        assert!(
            wait_for_file(&release_file(&dir), CHILD_HOLD_TIMEOUT),
            "the parent released the child within its bound"
        );
        drop(guard);
    }
}
