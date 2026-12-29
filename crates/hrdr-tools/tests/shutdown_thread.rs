//! Shutdown is heard though no runtime worker is free, and ends the process
//! though `restore` never returns. Each test runs itself again as the process
//! that gets the signal.
#![cfg(unix)]

// Keeps the test away from the real profile.
extern crate hrdr_test_support;

use std::io::{
    BufRead as _,
    BufReader,
    Read as _,
    Write as _,
};
use std::os::unix::process::ExitStatusExt as _;
use std::process::{
    Child,
    ChildStdout,
    Command,
    Stdio,
};
use std::time::{
    Duration,
    Instant,
};

use hrdr_tools::Shutdown;

/// Set for the process that gets the signal.
const CHILD_ENV: &str = "HRDR_TEST_SHUTDOWN_CHILD";

/// Bounds a wait that only a failure reaches.
const HANG_GUARD: Duration = Duration::from_secs(30);

/// `SPAWN_SETTLE_TIMEOUT` in `proc.rs`: ending waits this long for a hung spawn.
const SPAWN_SETTLE_TIMEOUT: Duration = Duration::from_secs(2);

/// Runs allowed to come too late for the wait before the test gives up.
const ATTEMPTS: u32 = 5;

const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;

fn say(line: &str) {
    // Past the test harness's capture.
    let mut out = std::io::stdout();
    writeln!(out, "{line}")
        .and_then(|()| out.flush())
        .expect("say");
}

/// Start a `sleep` in a group of its own, listen for `wanted` with `restore`,
/// then run `then` and block the only thread of the only runtime.
fn signalled_child(wanted: &[Shutdown], restore: fn(), then: fn()) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        // A grandchild: once killed it is reaped by init, not left a zombie of
        // this blocked process.
        say("");
        let mut shell = tokio::process::Command::new("sh");
        shell.args(["-c", "sleep 60 >/dev/null & echo sleeper $!; wait"]);
        let _started = hrdr_tools::spawn_group(&mut shell).expect("sh starts");
        hrdr_tools::end_groups_on_shutdown(wanted, restore).expect("listening");
        then();
        say("listening");
        std::thread::sleep(HANG_GUARD * 2);
    });
}

/// The process under test, once it listens, with what it started.
struct Signalled {
    child: Child,
    stdout: BufReader<ChildStdout>,
    sleeper: u32,
}

impl Signalled {
    /// Run `test` again as the child.
    fn start(test: &str) -> Signalled {
        let mut command = Command::new(std::env::current_exe().expect("the test binary"));
        command
            .args(["--exact", test, "--nocapture"])
            .env(CHILD_ENV, "1")
            .stdout(Stdio::piped());
        hrdr_test_support::with_default_sigint(&mut command);
        let mut child = command.spawn().expect("spawn");
        let mut stdout = BufReader::new(child.stdout.take().expect("piped"));
        let mut sleeper = None;
        let mut line = String::new();
        let mut listening = false;
        // The harness's own words come first.
        while !(listening && sleeper.is_some()) {
            line.clear();
            assert_ne!(
                stdout.read_line(&mut line).expect("read"),
                0,
                "the child never listened"
            );
            if let Some(pid) = line.trim_end().strip_prefix("sleeper ") {
                sleeper = Some(pid.parse().expect("a pid"));
            }
            listening |= line.trim_end() == "listening";
        }
        Signalled {
            child,
            stdout,
            sleeper: sleeper.expect("the sleeper's pid"),
        }
    }

    fn signal(&self, which: &str) {
        let sent = Command::new("kill")
            .arg(format!("-{which}"))
            .arg(self.child.id().to_string())
            .status()
            .expect("run kill");
        assert!(sent.success(), "kill -{which}");
    }

    fn wait_for_the_sleeper_to_end(&self) {
        let start = Instant::now();
        while hrdr_tools::process_alive(self.sleeper) {
            assert!(start.elapsed() < HANG_GUARD, "the group is still running");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Wait for the process to end, and return the signal that ended it.
    fn ended_by(&mut self) -> Option<i32> {
        let start = Instant::now();
        let status = loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                break status;
            }
            if start.elapsed() > HANG_GUARD {
                let _ = self.child.kill();
                panic!("the signal did not end the process");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        status.signal()
    }

    /// Check that the process ends by `signal`, and return what else it said.
    fn ends_by(mut self, signal: i32) -> String {
        assert_eq!(self.ended_by(), Some(signal));
        self.wait_for_the_sleeper_to_end();
        let mut said = String::new();
        // What a `sleep` left running would hold open goes nowhere.
        self.stdout.read_to_string(&mut said).expect("read");
        said
    }
}

#[test]
fn a_signal_ends_a_process_whose_runtime_is_blocked() {
    if std::env::var_os(CHILD_ENV).is_some() {
        return signalled_child(&[Shutdown::Terminate], || say("restored"), || {});
    }
    let signalled = Signalled::start("a_signal_ends_a_process_whose_runtime_is_blocked");

    signalled.signal("TERM");

    let said = signalled.ends_by(SIGTERM);
    assert!(said.contains("restored"), "{said:?}");
}

#[test]
fn a_restore_that_never_returns_does_not_keep_the_process() {
    if std::env::var_os(CHILD_ENV).is_some() {
        let hang = || {
            say("restoring");
            std::thread::sleep(HANG_GUARD * 2);
        };
        return signalled_child(&[Shutdown::Terminate], hang, || {});
    }
    let signalled = Signalled::start("a_restore_that_never_returns_does_not_keep_the_process");

    signalled.signal("TERM");

    let said = signalled.ends_by(SIGTERM);
    assert!(said.contains("restoring"), "{said:?}");
}

/// A spawn still under way 5 s later, as a hung one would be.
fn hang_a_spawn() {
    let (mut forked, mut forked_tx) = std::io::pipe().expect("pipe");
    let mut command = tokio::process::Command::new("true");
    // SAFETY: between fork and exec the closure only writes a byte to a pipe it
    // owns and sleeps, both async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            forked_tx.write_all(&[0])?;
            libc::sleep(5);
            Ok(())
        });
    }
    let runtime = tokio::runtime::Handle::current();
    std::thread::spawn(move || {
        let _entered = runtime.enter();
        let _ = hrdr_tools::spawn_group(&mut command);
    });
    forked.read_exact(&mut [0]).expect("the child is forked");
}

/// The second signal lands while ending still waits for a spawn.
#[test]
fn a_second_signal_ends_a_process_waiting_on_a_spawn() {
    if std::env::var_os(CHILD_ENV).is_some() {
        return signalled_child(
            &[Shutdown::Terminate, Shutdown::Interrupt],
            || {},
            hang_a_spawn,
        );
    }
    for _ in 0..ATTEMPTS {
        let mut signalled = Signalled::start("a_second_signal_ends_a_process_waiting_on_a_spawn");

        let first = Instant::now();
        signalled.signal("TERM");
        signalled.wait_for_the_sleeper_to_end();
        // Sent from here: starting a `kill` process takes too long on a loaded
        // machine.
        let pid = libc::pid_t::try_from(signalled.child.id()).expect("a pid");
        let interrupt = || {
            // SAFETY: the child is not reaped yet, so the pid is still its own.
            assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
        };
        interrupt();
        // The wait began after `first`, so a signal sent by now was inside it.
        let in_time = first.elapsed() < SPAWN_SETTLE_TIMEOUT;
        // Sent again, as the shutdown thread may not have restored the default
        // yet, but not once the wait could be over.
        while first.elapsed() < SPAWN_SETTLE_TIMEOUT / 2
            && signalled.child.try_wait().expect("try_wait").is_none()
        {
            std::thread::sleep(Duration::from_millis(5));
            if signalled.child.try_wait().expect("try_wait").is_none() {
                interrupt();
            }
        }

        let ended_by = signalled.ended_by();
        if ended_by == Some(SIGINT) {
            // The hung spawn holds stdout: let it end before the test does.
            signalled
                .stdout
                .read_to_string(&mut String::new())
                .expect("read");
            return;
        }
        assert!(!in_time, "the second signal was not heeded: {ended_by:?}");
    }
    eprintln!("skipping: the second signal came too late {ATTEMPTS} times");
}
