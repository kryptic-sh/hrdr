//! What the spawning tests need from the machine — a shell, a Python — and the
//! one probe the tree-kill tests share.
//!
//! Every resolver here skips locally and fails on CI (see
//! [`hrdr_test_support::skip_for_want_of`]), so a runner missing a prerequisite
//! cannot report a test that exercised nothing as passed.

use std::path::{
    Path,
    PathBuf,
};
use std::time::{
    Duration,
    Instant,
};

use crate::Shell;

/// The shell hrdr itself would run commands through on this machine.
///
/// Tests take this rather than naming `Shell::Bash`: on Windows `bash` on `PATH`
/// is usually the WSL launcher, which cannot run anything without a distro, while
/// Git for Windows' `sh` beside it is exactly what a real session there detects.
pub(crate) fn shell() -> Option<Shell> {
    let found = Shell::detect();
    if hrdr_test_support::skip_for_want_of("a shell (bash or sh)", found.is_some()) {
        return None;
    }
    found
}

/// A working Python 3 interpreter, for the mock MCP and LSP servers.
///
/// Probed by running it, not by `which`: on Windows `python3` can resolve to the
/// Microsoft Store alias, which exists on `PATH` and runs nothing.
pub(crate) fn python() -> Option<&'static str> {
    let found = ["python3", "python"].into_iter().find(|exe| {
        std::process::Command::new(exe)
            .arg("--version")
            .output()
            .is_ok_and(|o| {
                o.status.success() && String::from_utf8_lossy(&o.stdout).starts_with("Python 3")
            })
    });
    if hrdr_test_support::skip_for_want_of("a Python 3 interpreter", found.is_some()) {
        return None;
    }
    found
}

/// The `timeout_secs` the deadline tests give a command that prints and then
/// sleeps. It must outlast the interpreter's startup — under Git Bash on Windows
/// that takes seconds when the suite runs in parallel — or the output those
/// tests check survives the kill was never written at all. PowerShell on a
/// loaded Windows CI runner has outlasted 5s.
pub(crate) const PRINT_THEN_SLEEP_TIMEOUT_SECS: u64 = 10;

/// How long the kill tests wait for a grandchild to start. Only a machine that
/// never starts it waits this long.
const GRANDCHILD_START_LIMIT: Duration = Duration::from_secs(60);

/// How long a grandchild that is still alive gets to answer. It looks for the
/// question ten times a second, so this is headroom for a loaded machine.
const GRANDCHILD_ANSWER_LIMIT: Duration = Duration::from_secs(10);

/// How many times a grandchild looks for the question, a tenth of a second apart,
/// before it ends by itself: at least five minutes, longer than the two limits
/// above together. A test process that is killed asks nothing and removes
/// nothing.
const GRANDCHILD_LOOKS: u32 = 3000;

/// A backgrounded process that says when it runs and, asked later, whether it is
/// still alive.
///
/// It talks through marker files, the portable probe: a pid from `$!` is an MSYS
/// pid under Git Bash, which no Windows API can look up. A test that a grandchild
/// was *killed* passes just as well if it never ran, so such a test waits for
/// [`wait_running`](Self::wait_running) or
/// [`block_until_running`](Self::block_until_running) before the kill.
/// `backgrounded_child_survives_a_successful_run` is the control that a living one
/// answers.
pub(crate) struct Grandchild {
    dir: PathBuf,
}

impl Grandchild {
    /// A grandchild that keeps its markers in `dir`. It ends when it has answered,
    /// when `dir` is gone, or after [`GRANDCHILD_LOOKS`].
    pub(crate) fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
        }
    }

    fn running(&self) -> PathBuf {
        self.dir.join("grandchild-running")
    }

    fn asked(&self) -> PathBuf {
        self.dir.join("grandchild-asked")
    }

    fn alive(&self) -> PathBuf {
        self.dir.join("grandchild-alive")
    }

    /// The shell fragment that starts it in the background.
    pub(crate) fn fragment(&self, shell: Shell) -> String {
        let quote = |path: PathBuf| shell.quote(&path.to_string_lossy());
        let (running, asked, alive) = (
            quote(self.running()),
            quote(self.asked()),
            quote(self.alive()),
        );
        let dir = quote(self.dir.clone());
        match shell {
            Shell::Bash | Shell::Posix => format!(
                "(touch {running}; n=0; \
                 while [ -d {dir} ] && [ ! -e {asked} ] && [ $n -lt {GRANDCHILD_LOOKS} ]; \
                 do sleep 0.1; n=$((n + 1)); done; \
                 [ -e {asked} ] && touch {alive}) </dev/null >/dev/null 2>&1 &"
            ),
            // No `-Force` on `New-Item`: it would bring a removed directory back.
            Shell::PowerShell => format!(
                "Start-Process -WindowStyle Hidden -FilePath powershell.exe -ArgumentList @('-NoProfile','-NonInteractive','-Command',{script})",
                script = Shell::PowerShell.quote(&format!(
                    "New-Item -ItemType File -Path {running} | Out-Null; $n = 0; \
                     while ((Test-Path {dir}) -and -not (Test-Path {asked}) -and ($n -lt {GRANDCHILD_LOOKS})) \
                     {{ Start-Sleep -Milliseconds 100; $n++ }}; \
                     if (Test-Path {asked}) {{ New-Item -ItemType File -Path {alive} | Out-Null }}"
                )),
            ),
        }
    }

    /// A command that starts it and is then busy itself until it is killed.
    pub(crate) fn under_a_busy_leader(&self, shell: Shell) -> String {
        let fragment = self.fragment(shell);
        match shell {
            Shell::Bash | Shell::Posix => format!("{fragment} sleep 300"),
            Shell::PowerShell => format!("{fragment}; Start-Sleep -Seconds 300"),
        }
    }

    /// A command that starts it, waits until it runs and exits.
    pub(crate) fn left_by_its_leader(&self, shell: Shell) -> String {
        let fragment = self.fragment(shell);
        let running = shell.quote(&self.running().to_string_lossy());
        match shell {
            Shell::Bash | Shell::Posix => {
                format!("{fragment} while [ ! -e {running} ]; do sleep 0.1; done")
            }
            Shell::PowerShell => format!(
                "{fragment}; while (-not (Test-Path {running})) {{ Start-Sleep -Milliseconds 100 }}"
            ),
        }
    }

    /// Wait until it runs.
    pub(crate) async fn wait_running(&self) {
        assert!(
            appears(&self.running(), GRANDCHILD_START_LIMIT).await,
            "the grandchild never started, so killing it would prove nothing"
        );
    }

    /// Wait until it runs, blocking the thread. Joined after a run with a
    /// deadline on a current-thread runtime, this keeps the deadline from firing
    /// too early: no timer is polled meanwhile, however long the start takes.
    /// The run has to spawn its command before it first yields.
    pub(crate) async fn block_until_running(&self) {
        let started = Instant::now();
        while !self.running().exists() {
            assert!(
                started.elapsed() < GRANDCHILD_START_LIMIT,
                "the grandchild never started, so killing it would prove nothing. The run \
                 may have failed to start it, and this panic loses its result: await the run \
                 alone to see it"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Ask it, and report whether it answers.
    pub(crate) async fn is_alive(&self) -> bool {
        std::fs::write(self.asked(), "").expect("ask the grandchild");
        appears(&self.alive(), GRANDCHILD_ANSWER_LIMIT).await
    }
}

/// Whether `path` exists within `limit`.
async fn appears(path: &Path, limit: Duration) -> bool {
    let started = Instant::now();
    while started.elapsed() < limit {
        if path.exists() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    path.exists()
}
