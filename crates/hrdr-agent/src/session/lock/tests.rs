use super::super::tests::{
    state,
    with_test_env,
};
use super::super::*;
use super::*;

// ── unique_session_id ─────────────────────────────────────────────────────

#[test]
fn unique_session_id_returns_plain_slug_when_dir_absent() {
    let (id, _res) = unique_session_id("/nonexistent/hrdr/test/path/12345", "my session");
    assert_eq!(id, "my-session");
}

#[test]
fn unique_session_id_appends_suffix_on_collision() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let (id, _res) = unique_session_id(&cwd, "chat");
        assert_eq!(id, "chat");
        Session::new(state("chat", &cwd))
            .save("chat", true)
            .unwrap();
        let (id, _res) = unique_session_id(&cwd, "chat");
        assert_eq!(id, "chat-2");
    });
}

/// The lock file created by `unique_session_id` is released by the
/// [`Reservation`] guard's drop, not by `Session::save`: a save that deletes
/// the lock by path would delete a lock a second instance had reclaimed.
#[test]
fn reservation_lock_survives_save_and_cleans_up_on_drop() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let dir = session_dir(&cwd);
        let _ = std::fs::create_dir_all(&dir);

        let (id, reservation) = unique_session_id(&cwd, "cleanup test");
        assert_eq!(id, "cleanup-test");
        let lock = dir.join(".cleanup-test.lock");
        assert!(lock.exists(), "lock file exists after reservation");

        // Save leaves the lock in place; the guard releases it.
        Session::new(state("cleanup", &cwd))
            .save(&id, true)
            .unwrap();
        assert!(lock.exists(), "save must not remove the reservation lock");
        drop(reservation);
        assert!(!lock.exists(), "the reservation drop removed the lock");
    });
}

/// Two reservations without an intervening save produce different ids
/// (the second process would get the next suffix).
#[test]
fn unique_session_id_two_reservations_get_different_ids() {
    with_test_env(|_tmp| {
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let (first, _res1) = unique_session_id(&cwd, "multi");
        let (second, _res2) = unique_session_id(&cwd, "multi");
        assert_eq!(first, "multi");
        assert_eq!(second, "multi-2", "second reservation gets next suffix");
    });
}

/// A stale lock file (old timestamp, dead PID) is reaped by
/// `unique_session_id` so the candidate can be claimed.
#[test]
fn stale_lock_is_reaped() {
    // Under the env lock: `session_dir` is evaluated twice (here and inside
    // `unique_session_id`) and resolves through `XDG_DATA_HOME`, which a
    // parallel `with_test_env` test mutates.
    with_test_env(|tmp| {
        let dir = tmp.path().join("p");
        std::fs::create_dir(&dir).unwrap();
        let cwd = dir.to_str().unwrap().to_string();

        let sdir = session_dir(&cwd);
        let _ = std::fs::create_dir_all(&sdir);
        let lock_path = sdir.join(".stale-cand.lock");

        // Create a lock with an old timestamp and a PID that (almost
        // certainly) does not exist.
        let old_ts = hrdr_tools::unix_now().saturating_sub(STALE_LOCK_AGE_SECS + 60);
        std::fs::write(&lock_path, format!("4294967294 {old_ts}")).unwrap();

        let (id, _res) = unique_session_id(&cwd, "stale-cand");
        assert_eq!(id, "stale-cand", "stale lock was reaped");
    });
}

/// The [`Reservation`] guard releases the lock on drop, so a failed
/// save never leaves a permanent lock behind.
#[test]
fn reservation_cleans_up_lock_on_drop() {
    // `session_dir` resolves through `XDG_DATA_HOME`; run under the env
    // lock so a parallel `with_test_env` test can't flip the base dir
    // between the two `session_dir` evaluations here.
    with_test_env(|tmp| {
        let dir = tmp.path().join("p");
        std::fs::create_dir(&dir).unwrap();
        let cwd = dir.to_str().unwrap().to_string();
        let sdir = session_dir(&cwd);
        let _ = std::fs::create_dir_all(&sdir);
        let lock_path = sdir.join(".reservation-drop.lock");

        {
            let (id, _res) = unique_session_id(&cwd, "reservation-drop");
            assert_eq!(id, "reservation-drop");
            assert!(lock_path.exists(), "lock exists during reservation");
            // _res dropped here
        }
        assert!(!lock_path.exists(), "lock removed after Reservation::drop");
    });
}

/// A reservation whose lock was reaped as stale and re-claimed by a
/// different pid must survive its original holder's `Drop` — the
/// reap/reclaim race the pid-ownership check exists for (a recycled pid can
/// make a live holder's lock read as abandoned).
#[test]
fn reservation_drop_leaves_a_reclaimed_lock_alone() {
    let dir = tempfile::tempdir().unwrap();
    let lock_path = dir.path().join(".reclaimed.lock");
    let _res = try_reserve(dir.path(), "reclaimed").expect("a fresh id reserves");
    // A concurrent process reaped our lock as stale and re-claimed the path
    // with its own pid.
    let other_pid = std::process::id().wrapping_add(1);
    std::fs::write(
        &lock_path,
        format!("{other_pid} {}", hrdr_tools::unix_now()),
    )
    .unwrap();
    drop(_res);
    assert!(
        lock_path.exists(),
        "the old owner's Drop must not delete the new owner's lock"
    );
}

/// Two concurrent reservations for the same name get different ids.
#[test]
fn concurrent_unique_session_ids_are_different() {
    // Under the env lock: both threads must resolve the SAME sessions base
    // dir, and a parallel `with_test_env` test mutating `XDG_DATA_HOME`
    // could otherwise flip it under one of them (giving both the plain id).
    with_test_env(|tmp| {
        let dir = tmp.path().join("con");
        std::fs::create_dir(&dir).unwrap();
        let cwd = std::sync::Arc::new(dir.to_str().unwrap().to_string());

        let cwd1 = cwd.clone();
        let cwd2 = cwd.clone();
        let t1 = std::thread::spawn(move || {
            let sdir = session_dir(&cwd1);
            let _ = std::fs::create_dir_all(&sdir);
            unique_session_id(&cwd1, "concurrent")
        });
        let t2 = std::thread::spawn(move || {
            let sdir = session_dir(&cwd2);
            let _ = std::fs::create_dir_all(&sdir);
            unique_session_id(&cwd2, "concurrent")
        });

        let (id1, _r1) = t1.join().unwrap();
        let (id2, _r2) = t2.join().unwrap();
        assert_ne!(id1, id2, "concurrent reservations get different ids");
    });
}

/// Both session lock files carry their owner's process lease at the field
/// the staleness check reads, so a crashed holder's lock is not kept alive
/// by whatever process inherits its pid.
#[test]
fn session_locks_record_the_owner_lease_where_it_is_read() {
    let Some(lease) = hrdr_tools::current_process_lease() else {
        return;
    };
    let lease_at = |path: &Path| {
        let content = std::fs::read_to_string(path).unwrap();
        content
            .split_whitespace()
            .nth(SESSION_LOCK_LEASE_FIELD)
            .map(str::to_owned)
    };
    let created = Some(lease.created.to_string());

    let dir = tempfile::tempdir().unwrap();
    let _open = acquire_open_lock(dir.path(), "chat").expect("fresh id acquires");
    assert_eq!(lease_at(&dir.path().join(".chat.open.lock")), created);

    let reservation = try_reserve(dir.path(), "reserved").expect("fresh id reserves");
    assert_eq!(lease_at(&reservation.lock_path), created);
}

// ── open lock (per-session ownership) ──────────────────────────────────────

/// A fresh acquire writes `PID TIMESTAMP` into `.{id}.open.lock`, and the
/// guard's `Drop` removes the file.
#[test]
fn open_lock_acquire_writes_owner_and_drop_releases() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".chat.open.lock");
    {
        let _lock = acquire_open_lock(dir.path(), "chat").expect("fresh id acquires");
        assert!(path.exists(), "lock file exists while the guard is held");
        let content = std::fs::read_to_string(&path).unwrap();
        let mut parts = content.split_whitespace();
        let pid: u32 = parts.next().unwrap().parse().unwrap();
        let ts: u64 = parts.next().unwrap().parse().unwrap();
        assert_eq!(pid, std::process::id(), "records this process's PID");
        assert!(ts > 0, "records a timestamp");
        // _lock dropped here
    }
    assert!(!path.exists(), "Drop removes the lock file");
}

/// An open-lock reaped as stale and re-claimed by a different pid must
/// survive its original holder's `Drop` — the same reap/reclaim race the
/// reservation test above guards.
#[test]
fn open_lock_drop_leaves_a_reclaimed_lock_alone() {
    let dir = tempfile::tempdir().unwrap();
    let lock_path = dir.path().join(".chat.open.lock");
    let _lock = acquire_open_lock(dir.path(), "chat").expect("fresh id acquires");
    // A concurrent process reaped our lock as stale and re-claimed the path
    // with its own pid.
    let other_pid = std::process::id().wrapping_add(1);
    std::fs::write(
        &lock_path,
        format!("{other_pid} {}", hrdr_tools::unix_now()),
    )
    .unwrap();
    drop(_lock);
    assert!(
        lock_path.exists(),
        "the old owner's Drop must not delete the new owner's lock"
    );
}

/// The degraded un-backed guard — an acquire whose create failed for a
/// reason other than contention, so no lock file was ever created — drops
/// cleanly: the ownership read of an absent file fails and nothing is
/// removed (or created).
#[test]
fn unbacked_guard_drop_is_benign() {
    let dir = tempfile::tempdir().unwrap();
    let lock_path = dir.path().join(".never-created.open.lock");
    let guard = SessionLock {
        lock_path: lock_path.clone(),
        session_id: "never-created".to_string(),
        backed: false,
        pid: std::process::id(),
        created: hrdr_tools::current_process_lease().map(|lease| lease.created),
    };
    drop(guard);
    assert!(
        !lock_path.exists(),
        "an un-backed guard leaves no lock file behind"
    );
}

#[test]
fn existing_session_lock_creation_error_refuses_unbacked_guard() {
    let dir = tempfile::tempdir().unwrap();
    let not_a_directory = dir.path().join("not-a-directory");
    std::fs::write(&not_a_directory, b"file").unwrap();
    assert!(
        acquire_existing_open_lock(&not_a_directory, "chat").is_err(),
        "the strict existing-session path must not fabricate an unbacked lock"
    );
    let degraded = acquire_open_lock(&not_a_directory, "chat").unwrap();
    assert!(
        !degraded.is_backed(),
        "new-session mode preserves degradation"
    );
}

#[test]
fn open_lock_records_its_backing_and_exact_session() {
    let dir = tempfile::tempdir().unwrap();
    let lock = acquire_open_lock(dir.path(), "My Session").unwrap();
    assert!(lock.is_backed());
    assert!(lock.guards("my-session"));
    assert!(!lock.guards("other-session"));
}

/// A second acquire while the first guard is alive is refused with the live
/// owner's PID.
#[test]
fn open_lock_second_acquire_is_busy() {
    let dir = tempfile::tempdir().unwrap();
    let _held = acquire_open_lock(dir.path(), "chat").expect("first acquire");
    let err = acquire_open_lock(dir.path(), "chat").expect_err("second is refused");
    assert_eq!(
        err.pid,
        std::process::id(),
        "SessionBusy names the live owner"
    );
}

/// Dead-PID reclaim: a lock left by a process that no longer exists (old
/// timestamp, never-alive PID) is reaped so the acquire succeeds. This is the
/// crash auto-cleanup — remove the `is_stale_lock` reap branch in
/// `acquire_open_lock` and this test fails with `SessionBusy` instead.
#[test]
fn open_lock_dead_pid_is_reclaimed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".chat.open.lock");
    let old_ts = hrdr_tools::unix_now().saturating_sub(STALE_LOCK_AGE_SECS + 60);
    // 4294967294 (u32::MAX - 1) is almost certainly not a live PID.
    std::fs::write(&path, format!("4294967294 {old_ts}")).unwrap();
    let lock = acquire_open_lock(dir.path(), "chat").expect("stale lock is reclaimed");
    assert!(path.exists(), "the reclaimed lock is now ours");
    drop(lock);
}

/// A live, recent lock (this process's PID, current timestamp) is NOT
/// reclaimed — it is respected as busy.
#[test]
fn open_lock_live_recent_is_not_reclaimed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".chat.open.lock");
    std::fs::write(
        &path,
        format!("{} {}", std::process::id(), hrdr_tools::unix_now()),
    )
    .unwrap();
    let err = acquire_open_lock(dir.path(), "chat").expect_err("live lock is not stolen");
    assert_eq!(err.pid, std::process::id());
}

/// `Session::open_path` refuses (without loading) when the open-lock is held,
/// and returns the session + guard when it is free.
#[test]
fn open_path_refuses_when_busy_and_opens_when_free() {
    with_test_env(|tmp| {
        let cwd = tmp.path().join("p");
        std::fs::create_dir(&cwd).unwrap();
        let cwd = cwd.to_str().unwrap().to_string();
        Session::new(state("My Chat", &cwd))
            .save("my-chat", true)
            .unwrap();
        let path = session_file_path(&cwd, "my-chat");

        // Hold the open-lock, so open_path must refuse.
        let held = acquire_open_lock(&session_dir(&cwd), "my-chat").unwrap();
        match Session::open_path(&path, true) {
            Err(OpenError::Busy { pid, .. }) => assert_eq!(pid, std::process::id()),
            other => panic!("expected Busy, got {other:?}"),
        }
        drop(held);

        // Free now: open_path loads and hands back the guard.
        let (session, _lock) = Session::open_path(&path, true).expect("opens when free");
        assert_eq!(session.state.name, "My Chat");
    });
}

/// The open-lock file name is distinct from the `.{id}.lock` reservation, and
/// `Session::save` (which removes the reservation) leaves the open-lock alone.
#[test]
fn open_lock_is_distinct_from_reservation_and_survives_save() {
    with_test_env(|tmp| {
        let cwd = tmp.path().join("p");
        std::fs::create_dir(&cwd).unwrap();
        let cwd = cwd.to_str().unwrap().to_string();
        // A first save creates the session directory (and the file).
        Session::new(state("My Chat", &cwd))
            .save("my-chat", true)
            .unwrap();
        let sdir = session_dir(&cwd);

        let _held = acquire_open_lock(&sdir, "my-chat").unwrap();
        let open_lock = sdir.join(".my-chat.open.lock");
        let reservation = sdir.join(".my-chat.lock");
        assert_ne!(open_lock, reservation, "distinct file names");
        assert!(open_lock.exists(), "open-lock file was created");

        // Simulate a stray reservation lock next to the open-lock.
        std::fs::write(&reservation, format!("{} 0", std::process::id())).unwrap();

        // A save must not remove either lock: both are released by their own
        // pid-guarded Drops (`SessionLock`/`Reservation`), never by `save`
        // deleting by path.
        Session::new(state("My Chat", &cwd))
            .save("my-chat", true)
            .unwrap();
        assert!(
            open_lock.exists(),
            "save must not remove the live open-lock"
        );
        assert!(
            reservation.exists(),
            "save must not remove the reservation lock"
        );
    });
}
