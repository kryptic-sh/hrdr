//! Ending every process group. A test binary of its own: it cannot be undone.
#![cfg(unix)]

// Keeps the test away from the real profile.
extern crate hrdr_test_support;

use std::time::Duration;

/// Bounds a wait that only a failure reaches.
const HANG_GUARD: Duration = Duration::from_secs(30);

fn sleeper() -> (tokio::process::Child, hrdr_tools::GroupKill) {
    let mut cmd = tokio::process::Command::new("sleep");
    cmd.arg("60").kill_on_drop(true);
    hrdr_tools::spawn_group(&mut cmd).expect("sleep starts")
}

async fn assert_killed(mut child: tokio::process::Child) {
    use std::os::unix::process::ExitStatusExt as _;
    let status = tokio::time::timeout(HANG_GUARD, child.wait())
        .await
        .expect("the child is still running")
        .expect("wait");
    assert_eq!(status.signal(), Some(9), "{status:?}");
}

#[tokio::test]
async fn ending_kills_every_group_and_starts_no_more() {
    let (running, _running_group) = sleeper();
    let (mut released, mut released_group) = sleeper();
    released_group.release();
    assert!(!hrdr_tools::process_groups_ended());

    hrdr_tools::end_all_process_groups();

    assert!(hrdr_tools::process_groups_ended());
    assert_killed(running).await;
    // What was released on purpose outlives hrdr.
    // A kill lands well within this.
    tokio::time::timeout(Duration::from_secs(1), released.wait())
        .await
        .expect_err("the released group was killed");
    let mut late = tokio::process::Command::new("sleep");
    late.arg("60").kill_on_drop(true);
    assert!(hrdr_tools::spawn_group(&mut late).is_err());
}
