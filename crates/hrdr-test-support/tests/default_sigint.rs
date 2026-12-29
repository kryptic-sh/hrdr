//! [`hrdr_test_support::with_default_sigint`] against a parent that ignores the
//! signal.
#![cfg(unix)]

extern crate hrdr_test_support;

use std::os::unix::process::{
    CommandExt as _,
    ExitStatusExt as _,
};
use std::process::Command;

/// A shell that interrupts itself, started as from a parent that ignores `SIGINT`.
fn interrupts_itself() -> Command {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "kill -INT $$; exit 7"]);
    // SAFETY: only calls `signal`, which is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_IGN);
            Ok(())
        });
    }
    cmd
}

#[test]
fn a_child_can_be_interrupted_though_its_parent_ignores_the_signal() {
    let inherited = interrupts_itself().status().unwrap();
    assert_eq!(inherited.code(), Some(7), "the signal did nothing");

    let mut cmd = interrupts_itself();
    let reset = hrdr_test_support::with_default_sigint(&mut cmd)
        .status()
        .unwrap();
    assert_eq!(reset.signal(), Some(libc::SIGINT), "{reset:?}");
}
