//! Ending while a spawn is under way. A test binary of its own: it cannot be
//! undone.
#![cfg(unix)]

// Keeps the test away from the real profile.
extern crate hrdr_test_support;

use std::io::{
    Read as _,
    Write as _,
};
use std::os::unix::process::ExitStatusExt as _;
use std::time::Duration;

/// Bounds a wait that only a failure reaches.
const HANG_GUARD: Duration = Duration::from_secs(30);

/// The spawn is held between the fork and the exec, so ending runs while the
/// child is not yet listed.
#[tokio::test(flavor = "multi_thread")]
async fn ending_waits_for_the_child_being_spawned_and_kills_it() {
    let (mut forked, mut forked_tx) = std::io::pipe().expect("pipe");
    let (mut release_rx, mut release) = std::io::pipe().expect("pipe");
    let mut cmd = tokio::process::Command::new("sleep");
    cmd.arg("60").kill_on_drop(true);
    // SAFETY: between fork and exec the closure only writes and reads a byte of
    // pipes it owns, both async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            forked_tx.write_all(&[0])?;
            release_rx.read_exact(&mut [0])
        });
    }
    let spawning = tokio::task::spawn_blocking(move || hrdr_tools::spawn_group(&mut cmd));
    tokio::task::spawn_blocking(move || forked.read_exact(&mut [0]))
        .await
        .expect("join")
        .expect("the child is forked");

    let ending = tokio::task::spawn_blocking(hrdr_tools::end_all_process_groups);
    while !hrdr_tools::process_groups_ended() {
        tokio::task::yield_now().await;
    }
    // Ending that did not wait is over well within this.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let waited = !ending.is_finished();
    release.write_all(&[0]).expect("release");

    let (mut child, _group) = spawning.await.expect("join").expect("sleep starts");
    ending.await.expect("join");
    assert!(waited, "ended with a spawn under way");
    let status = tokio::time::timeout(HANG_GUARD, child.wait())
        .await
        .expect("the child is still running")
        .expect("wait");
    assert_eq!(status.signal(), Some(9), "{status:?}");
}
