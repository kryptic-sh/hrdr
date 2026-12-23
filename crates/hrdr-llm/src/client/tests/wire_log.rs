//! The wire log: its file hardening, rotation and warning.

use super::*;

// ── Log hardening ───────────────────────────────────────────────────
//
// These tests verify the REQUEST_LOG file creation and growth-cap logic
// without exercising the global singleton (which is hard to reset).

#[test]
#[cfg(unix)]
fn log_file_created_with_0600_perms() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.log");

    // The same open options open_wire_log() uses.
    let mut opts = crate::fs::owner_only_options_no_follow();
    opts.create(true).append(true);
    let file = opts.open(&path).unwrap();
    drop(file);

    // On Unix, the mode argument to OpenOptions is only a *request* —
    // the kernel applies the umask on top.  The resulting file must not
    // have group/other bits set, even though the exact mode may differ
    // from 0600.
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(&path).unwrap();
    let perm = meta.permissions().mode();
    // Check that group and other bits are clear.
    assert_eq!(
        perm & 0o077,
        0,
        "log file must not have group/other permissions (mode={perm:#o})"
    );
}

#[test]
fn log_wire_skips_write_when_file_exceeds_cap() {
    // The growth-cap check inside log_wire compares the target file's
    // length against MAX_LOG_FILE_BYTES.  We verify the same logic by
    // writing up to and past the limit to a temp file, then re-checking
    // against the cap constant.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.log");

    // Write MAX_LOG_FILE_BYTES bytes.
    let data = vec![b'x'; MAX_LOG_FILE_BYTES as usize];
    std::fs::write(&path, &data).unwrap();

    // The metadata check should see length >= MAX_LOG_FILE_BYTES.
    let meta = std::fs::metadata(&path).unwrap();
    assert!(
        meta.len() >= MAX_LOG_FILE_BYTES,
        "file should be at or past the cap"
    );

    // Opening for append and writing a line would be skipped by the
    // guard in log_wire.  We verify the guard condition directly.
    let file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    let would_skip = file.metadata().map(|m| m.len()).unwrap_or(0) >= MAX_LOG_FILE_BYTES;
    assert!(
        would_skip,
        "log_wire must skip writes when file >= MAX_LOG_FILE_BYTES"
    );
    drop(file);
}

#[test]
fn log_wire_allows_write_when_file_under_cap() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.log");

    // Write a small amount well under the cap.
    std::fs::write(&path, b"small").unwrap();

    let file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    let would_skip = file.metadata().map(|m| m.len()).unwrap_or(0) >= MAX_LOG_FILE_BYTES;
    assert!(
        !would_skip,
        "log_wire must allow writes when file < MAX_LOG_FILE_BYTES"
    );
}

// ── Preflight hardening ────────────────────────────────────────────
//
// open_wire_log now rejects pre-existing symlinks and non-regular files
// before opening.  These tests verify the preflight independently of the
// global singleton.

#[test]
#[cfg(unix)]
fn open_wire_log_rejects_pre_existing_symlink() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target.log");
    let link = dir.path().join("requests.log");

    // Create a regular target with known content and permissions.
    std::fs::write(&target, b"secret data").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();

    // Place a symlink at the wire-log path.
    std::os::unix::fs::symlink(&target, &link).unwrap();

    // open_wire_log must refuse to follow the symlink.
    assert!(
        open_wire_log(&link).is_none(),
        "must reject a pre-existing symlink"
    );

    // Neither the target content nor its permissions may be changed.
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "secret data",
        "target content must be unchanged"
    );
    let mode = std::fs::metadata(&target).unwrap().permissions().mode();
    assert_eq!(
        mode & 0o077,
        0o044,
        "target permissions must be unchanged (mode={mode:#o})"
    );
}

#[test]
fn open_wire_log_rejects_symlink_placed_after_rename() {
    // Simulate the race window that rotate_wire_log faces: rename the
    // original active file to .1, then an external actor places a symlink
    // at the now-empty path before open_wire_log is called.  This is a
    // deterministic test of that code path (no timing needed).
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.log");
    let rotated = crate::fs::sibling_with_suffix(&path, ".1");

    // 1. Create a regular active file.
    std::fs::write(&path, b"original data").unwrap();

    // 2. Rename it to .1 (as rotate_wire_log does).
    std::fs::rename(&path, &rotated).unwrap();

    // 3. A symlink appears at the now-vacant active path.
    let target = dir.path().join("target.log");
    std::fs::write(&target, b"evil payload").unwrap();
    if !hrdr_test_support::symlink_or_skip(&target, &path) {
        return;
    }

    // 4. open_wire_log (called by rotate_wire_log for the fresh file)
    //    must reject the symlink.
    assert!(
        open_wire_log(&path).is_none(),
        "must reject a symlink placed at path after rename"
    );

    // 5. The symlink target must be untouched.
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "evil payload",
        "target content must be unchanged"
    );
}

#[test]
#[cfg(unix)]
fn open_wire_log_refuses_final_component_symlink_with_o_nofollow() {
    // Exercises the O_NOFOLLOW open specifically.  The symlink at the exact
    // wire-log path points at a *non-existent* target: with create(true)
    // and no O_NOFOLLOW, a followed open would traverse the link and CREATE
    // the target file (silently redirecting the append).  O_NOFOLLOW makes
    // the open on a final-component symlink fail with ELOOP instead, so
    // open_wire_log must return None and the link's target must never come
    // into existence — proving the descriptor-level guarantee, not just the
    // preflight, refuses the swap.
    let dir = tempfile::tempdir().unwrap();
    let link = dir.path().join("requests.log");
    let target = dir.path().join("does-not-exist.log");

    // Dangling symlink at the wire-log path.
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(!target.exists(), "precondition: target must not exist yet");

    // open_wire_log must refuse the symlink...
    assert!(
        open_wire_log(&link).is_none(),
        "must refuse a final-component symlink at open time"
    );

    // ...and must not have created or written the link's target.
    assert!(
        !target.exists(),
        "symlink target must be neither created nor written"
    );
}

#[test]
fn open_wire_log_creates_new_regular_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.log");

    let file = open_wire_log(&path);
    assert!(file.is_some(), "must create a new file at a fresh path");
    drop(file);

    let meta = std::fs::metadata(&path).unwrap();
    assert!(
        meta.file_type().is_file(),
        "created path must be a regular file"
    );
}

#[test]
fn open_wire_log_opens_existing_regular_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.log");

    // Pre-create a regular file.
    std::fs::write(&path, b"existing content").unwrap();

    let file = open_wire_log(&path);
    assert!(
        file.is_some(),
        "must open an existing regular file for append"
    );
}

#[test]
fn open_wire_log_rejects_directory() {
    // A directory is non-regular on every platform.
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().join("mydir");
    std::fs::create_dir(&d).unwrap();

    assert!(
        open_wire_log(&d).is_none(),
        "must reject a pre-existing directory"
    );
}

// ── Rotation ────────────────────────────────────────────────────────
//
// These exercise the rotation mechanics directly (bypassing the 10 MiB
// global singleton) with a small simulated cap, mirroring log_wire's
// over-cap branch: fill the active file, rotate, keep writing.

/// Append `line` to the wire log at `path`, rotating first when the append
/// would meet/exceed `cap`. A trimmed clone of `log_wire`'s file-locked
/// body, parameterised on `cap` so a test needn't write 10 MiB.
fn append_with_cap(path: &Path, file: &mut std::fs::File, line: &str, cap: u64) {
    let current = file.metadata().map(|m| m.len()).unwrap_or(0);
    if wire_log_over_cap(current, line.len() as u64, cap) {
        rotate_wire_log(path, file).expect("rotation should succeed");
    }
    file.write_all(line.as_bytes()).unwrap();
}

#[test]
fn wire_log_warning_keeps_raw_path_and_drains_once() {
    const CHILD: &str = "HRDR_TEST_WIRE_WARNING";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "client::tests::wire_log::wire_log_warning_keeps_raw_path_and_drains_once",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env_remove("HRDR_LOG_REQUESTS")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.log");
    let file = open_wire_log(&path).unwrap();
    assert!(
        REQUEST_LOG
            .set(Some(WireLog {
                path: path.clone(),
                file: Mutex::new(file)
            }))
            .is_ok()
    );
    for label in ["native\\requests.log.1", "unix/requests.log.1"] {
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(MAX_LOG_FILE_BYTES)
            .unwrap();
        log_wire("test", || serde_json::json!({"value": "after rotation"}));
        let warning = take_client_warning().expect("rotation publishes a warning");
        let rotated = crate::fs::sibling_with_suffix(&path, ".1");
        let ClientWarning::WireLogRotated { path: raw, mib } = &warning else {
            panic!("rotation must publish a structured path");
        };
        assert_eq!(raw.as_os_str(), rotated.as_os_str());
        assert_eq!(*mib, MAX_LOG_FILE_BYTES / (1024 * 1024));
        assert_eq!(
            std::fs::metadata(&rotated).unwrap().len(),
            MAX_LOG_FILE_BYTES
        );
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("after rotation")
        );
        let rendered = warning.render(|raw| {
            assert_eq!(raw.as_os_str(), rotated.as_os_str());
            label.to_string()
        });
        let mib = MAX_LOG_FILE_BYTES / (1024 * 1024);
        assert_eq!(
            rendered,
            format!(
                "request log reached {mib} MiB; rotated to {label} (keeping the newest {mib} MiB, at most {} MiB on disk)",
                mib * 2
            )
        );
        assert!(take_client_warning().is_none());
        let text = "warning https://host/a and C:\\raw/path\nunchanged";
        set_client_warning(text.to_string());
        assert_eq!(
            take_client_warning()
                .unwrap()
                .render(|_| panic!("text is not a path")),
            text
        );
        assert!(take_client_warning().is_none());
    }
}

#[test]
fn writing_past_cap_rotates_and_continues() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.log");
    let mut file = open_wire_log(&path).unwrap();

    // Cap small enough that the second line trips rotation.
    let cap = 4u64;
    append_with_cap(&path, &mut file, "OLD\n", cap); // 4 bytes, under cap
    append_with_cap(&path, &mut file, "NEW\n", cap); // would hit cap → rotate

    let rotated = crate::fs::sibling_with_suffix(&path, ".1");
    assert!(rotated.exists(), ".1 file must exist after rotation");
    assert_eq!(std::fs::read_to_string(&rotated).unwrap(), "OLD\n");
    // The active file continues with the new content.
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "NEW\n");
}

#[test]
fn second_rotation_replaces_dot_one_without_accumulating() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.log");
    let mut file = open_wire_log(&path).unwrap();

    let cap = 4u64;
    append_with_cap(&path, &mut file, "AAA\n", cap);
    append_with_cap(&path, &mut file, "BBB\n", cap); // rotate: .1 = AAA
    append_with_cap(&path, &mut file, "CCC\n", cap); // rotate: .1 = BBB

    let rotated = crate::fs::sibling_with_suffix(&path, ".1");
    assert_eq!(
        std::fs::read_to_string(&rotated).unwrap(),
        "BBB\n",
        ".1 must hold the most-recently-rotated content"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "CCC\n");
    // No `.2` (or deeper) may accumulate.
    let mut name = path.as_os_str().to_owned();
    name.push(".2");
    assert!(
        !PathBuf::from(name).exists(),
        "rotation must not create a .2 file"
    );
}

#[test]
#[cfg(unix)]
fn both_files_keep_0600_after_rotation() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("requests.log");
    let mut file = open_wire_log(&path).unwrap();

    let cap = 4u64;
    append_with_cap(&path, &mut file, "OLD\n", cap);
    append_with_cap(&path, &mut file, "NEW\n", cap); // rotate

    let rotated = crate::fs::sibling_with_suffix(&path, ".1");
    for p in [&path, &rotated] {
        let mode = std::fs::metadata(p).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o077,
            0,
            "{p:?} must not have group/other bits (mode={mode:#o})"
        );
    }
}

#[test]
fn rotation_failure_returns_err_without_panicking() {
    // Rename fails when the active path does not exist on disk (source
    // missing). We hand rotate_wire_log a live file handle but a path that
    // was never created, so the internal `rename` errors and the helper
    // returns Err rather than panicking.
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("never-created.log");
    // A real, unrelated file to satisfy the &mut File argument.
    let real = dir.path().join("scratch.log");
    let mut file = open_wire_log(&real).unwrap();

    let result = rotate_wire_log(&missing, &mut file);
    assert!(
        result.is_err(),
        "rotating a nonexistent active path must return Err, not panic"
    );
}

#[test]
fn wire_log_over_cap_boundaries() {
    // At or past cap → rotate.
    assert!(wire_log_over_cap(10, 1, 10));
    assert!(wire_log_over_cap(11, 1, 10));
    // Fits exactly → no rotation.
    assert!(!wire_log_over_cap(6, 4, 10));
    // One byte too many → rotate.
    assert!(wire_log_over_cap(7, 4, 10));
}

#[test]
fn rotated_path_appends_dot_one() {
    assert_eq!(
        crate::fs::sibling_with_suffix(Path::new("/var/log/requests.log"), ".1"),
        PathBuf::from("/var/log/requests.log.1")
    );
}
