//! `write_script` against sibling threads that fork all the time. In a binary of
//! its own: the forked children briefly hold every descriptor of this process,
//! file locks included, which would disturb tests beside it.
#![cfg(unix)]

extern crate hrdr_test_support;

use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{
    AtomicBool,
    Ordering,
};
use std::time::Duration;

/// How long each forked child keeps the descriptors it inherited before its
/// exec closes them, normally microseconds. A child that did inherit a script's
/// write descriptor then still has it when the script is started. It does not
/// make a fork more likely to land while a script is open, so catching a helper
/// that opens the script here stays a matter of chance: hence many scripts, and
/// [`PADDING_BYTES`].
const HOLD: Duration = Duration::from_millis(2);

/// Padding after each script's `exit`, so that writing it takes longer and more
/// forks land meanwhile. Below Linux's 128 KiB limit on one argument, which is
/// how `write_script` passes the body.
const PADDING_BYTES: usize = 100_000;

const FORKING_THREADS: usize = 4;
const SCRIPTS: usize = 200;

/// Sets its flag when dropped, also by a panic: a scope joins its threads before
/// it passes a panic on, so a flag left unset would hang the test.
struct SetOnDrop<'a>(&'a AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Proves something only where the OS refuses to start a file that is open for
/// writing. Linux does; whether macOS does for a script is not established.
#[test]
fn a_written_script_starts_while_other_threads_fork() {
    let dir = tempfile::tempdir().unwrap();
    let body = format!("#!/bin/sh\nexit 0\n{}", "#".repeat(PADDING_BYTES));
    let done = AtomicBool::new(false);
    let failures = std::thread::scope(|scope| {
        let _stop_forking = SetOnDrop(&done);
        for _ in 0..FORKING_THREADS {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    let mut child = Command::new("/bin/sh");
                    child.args(["-c", ":"]);
                    // SAFETY: only sleeps, which is async-signal-safe.
                    unsafe {
                        child.pre_exec(|| {
                            std::thread::sleep(HOLD);
                            Ok(())
                        });
                    }
                    child.status().unwrap();
                }
            });
        }
        (0..SCRIPTS)
            .filter_map(|i| {
                let script = dir.path().join(format!("script-{i}.sh"));
                hrdr_test_support::write_script(&script, &body);
                Command::new(&script).status().err()
            })
            .collect::<Vec<_>>()
    });
    assert!(
        failures.is_empty(),
        "{} of {SCRIPTS} scripts did not start: {}",
        failures.len(),
        failures[0]
    );
}

#[test]
fn a_script_is_written_byte_for_byte_and_replaces_the_old_one() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("it's a script.sh");
    hrdr_test_support::write_script(&script, "a much longer first version\n");
    let body = "#!/bin/sh\nprintf '%s\\n' \"$1\" 100%\n\n";
    hrdr_test_support::write_script(&script, body);
    assert_eq!(std::fs::read_to_string(&script).unwrap(), body);
}
