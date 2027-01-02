//! A test can never touch the developer's real files — and no test has to ask.
//!
//! hrdr's user state lives under `$HOME` and the XDG roots: sessions, the
//! input history and the trusted-folder store in `$XDG_DATA_HOME/hrdr`,
//! `config.toml` / `auth.json` in `$XDG_CONFIG_HOME/hrdr`, the models.dev
//! catalog in `$XDG_CACHE_HOME/hrdr`. The code that writes them is the code under test: run an
//! agent, submit a message, pick a model, and the *developer's* store is what moves.
//! It did, for a long time — the owner's machine ended up with 3,179 junk `tmp-*`
//! session directories and a `last_model.json` the suite had quietly rewritten.
//!
//! The previous fix was a helper called from three test constructors. That only ever
//! protects the tests that remember it, and a new test written by someone who has
//! read no documentation remembers nothing. So the isolation moved to where it cannot
//! be forgotten: a **life-before-main constructor**.
//!
//! `sandbox_user_state` is a `#[ctor]`. Any binary that links this crate runs it at
//! load, before `main`, before the test harness has spawned a single thread — which is
//! also the only moment `std::env::set_var` is sound (it is `unsafe` in edition 2024
//! and racy once threads exist). It points `$HOME` and all four XDG roots at a
//! throwaway per-process directory. Only test binaries link this crate (it is a
//! dev-dependency, `publish = false`), so nothing here can reach a release build.
//!
//! Every crate in the workspace pulls it in with a single line in its crate root:
//!
//! ```ignore
//! #[cfg(test)] extern crate hrdr_test_support; // sandboxes $HOME before any test runs
//! ```
//!
//! and every `tests/*.rs` integration binary — its own crate, which does *not* get the
//! library's `#[cfg(test)]` code — carries the same line without the `cfg`. A bare
//! dev-dependency is not enough: rustc never links a crate nothing references, and an
//! unlinked ctor never runs (proven, and the reason for the `extern crate` line). Two
//! automatic checks keep that from rotting:
//!
//! * `tests/every_test_binary_is_sandboxed.rs` fails if any crate or any `tests/*.rs`
//!   in the workspace is missing the line.
//! * `tests/leak_guard.rs` runs the whole suite in a subprocess whose `$HOME` and XDG
//!   roots are a sentinel directory, and fails — naming the files — if anything lands
//!   in it.

use std::path::{
    Path,
    PathBuf,
};

#[cfg(unix)]
mod script;
#[cfg(unix)]
pub use script::write_script;

/// Env var the ctor exports: the sandbox root for this process.
const SANDBOX_ENV: &str = "HRDR_TEST_SANDBOX";
/// Env var the ctor exports: `$HOME` as it was *before* the sandbox replaced it, so a
/// test can assert it never wrote there.
const REAL_HOME_ENV: &str = "HRDR_TEST_REAL_HOME";

/// Child-test mode: leave `HOME` absent while keeping `USERPROFILE` sandboxed.
/// The ctor consumes this flag; its value must be `1`, never a profile path.
#[cfg(windows)]
pub const WINDOWS_USERPROFILE_CHILD_ENV: &str = "HRDR_TEST_WINDOWS_USERPROFILE_CHILD";

/// Point `$HOME` and every XDG root at a throwaway directory, before `main`.
///
/// Runs once per test binary, at load, single-threaded. `unsafe` marks the
/// attribute: the body calls `env::set_var` (unsafe in edition 2024), and ctor
/// 1.x requires the ctor to declare it.
#[ctor::ctor(unsafe)]
fn sandbox_user_state() {
    let root = std::env::temp_dir().join(format!("{SANDBOX_PREFIX}{}", std::process::id()));
    // A process with this pid is long gone; start from nothing.
    let _ = std::fs::remove_dir_all(&root);
    let home = root.join("home");
    for dir in ["home", "data", "config", "state", "cache", "runtime", "tmp"] {
        std::fs::create_dir_all(root.join(dir)).expect("a test sandbox is creatable");
    }
    hold_alive(&root, &SANDBOX_ALIVE);
    sweep_abandoned_sandboxes(&root);

    // SAFETY: a ctor runs before `main`, and therefore before the test harness has
    // created any thread. This is the one point in a test binary's life at which
    // `set_var` has no other thread to race.
    unsafe {
        // `USERPROFILE` is the home on Windows, where `HOME` is usually unset.
        if let Some(real) = ["HOME", "USERPROFILE"]
            .into_iter()
            .find_map(|var| std::env::var_os(var).filter(|h| !h.is_empty()))
        {
            std::env::set_var(REAL_HOME_ENV, real);
        }
        std::env::set_var(SANDBOX_ENV, &root);
        std::env::set_var("HOME", &home);
        #[cfg(windows)]
        {
            let profile_child = std::env::var_os(WINDOWS_USERPROFILE_CHILD_ENV);
            std::env::remove_var(WINDOWS_USERPROFILE_CHILD_ENV);
            if profile_child.as_deref() == Some(std::ffi::OsStr::new("1")) {
                std::env::remove_var("HOME");
            }
        }
        // hrdr's own `home_dir()` helpers fall back to this one where `HOME` is
        // unset. `dirs::home_dir()` does NOT read it on Windows — it asks the shell
        // API for the profile folder — so every user-state root below has to stay
        // set: a path that falls back to `dirs` is the real profile there.
        std::env::set_var("USERPROFILE", &home);
        std::env::set_var("XDG_DATA_HOME", root.join("data"));
        std::env::set_var("XDG_CONFIG_HOME", root.join("config"));
        std::env::set_var("XDG_STATE_HOME", root.join("state"));
        std::env::set_var("XDG_CACHE_HOME", root.join("cache"));
        // hrdr's `tool_output_base()` reads `XDG_RUNTIME_DIR`; override it so
        // session spool directories land under the test sandbox instead of the
        // real `/run/user/$UID`, which a Landlock sandbox inherited from the
        // parent process (the hrdr agent) would otherwise block.
        std::env::set_var("XDG_RUNTIME_DIR", root.join("runtime"));
        // Session messaging registers every running session in a per-user
        // discovery directory outside `$HOME` (`/tmp` on unix, the known
        // LocalAppData folder on Windows, which ignores the environment). Give
        // the suite its own, so a test session is never discoverable by — and
        // never discovers — the developer's real sessions.
        let ipc = ipc_parent(&root);
        // On unix it sits outside the sandbox root, so a run that skipped its dtors
        // can leave one for this pid; no live process can own it.
        let _ = std::fs::remove_dir_all(&ipc);
        std::fs::create_dir_all(&ipc)
            .unwrap_or_else(|e| panic!("cannot create test IPC dir {}: {e}", ipc.display()));
        hold_alive(&ipc, &IPC_ALIVE);
        std::env::set_var("HRDR_IPC_DIR", &ipc);
        // No test reaches models.dev. Building an `Agent` warms the catalog in the
        // background, which is right in production and wrong in a test suite:
        // hundreds of agents would each open a network request, making the suite
        // slow, flaky offline, and dependent on a third party being up. Tests that
        // need catalog data pin it with `HRDR_MODELS_PATH`, which takes precedence
        // over both the cache and any fetch.
        std::env::set_var("HRDR_DISABLE_MODELS_FETCH", "1");
        // No test auto-detects or spawns real ACP binaries (`agy`, `opencode`,
        // `gemini`, `claude-agent-acp`, `codex-acp`) from the developer's PATH.
        // Tests that exercise ACP auto-detection pass a synthetic PATH directly
        // to `acp_server_specs_in_path` / `detect_installed_acp_presets_in_path`.
        std::env::set_var("HRDR_DISABLE_ACP_AUTODETECT", "1");
    }
}

/// Delete the sandbox when the test binary exits — /tmp does not need one of these per
/// run. Best-effort: a leaked thread still holding a file is not worth a failure.
/// `unsafe` marks the attribute: the dtor runs at exit, outside normal Rust
/// runtime guarantees, so dtor 1.x requires the marker even for safe bodies.
#[dtor::dtor(unsafe)]
fn remove_sandbox() {
    if let Some(root) = std::env::var_os(SANDBOX_ENV) {
        let root = PathBuf::from(root);
        let _ = std::fs::remove_dir_all(ipc_parent(&root));
        let _ = std::fs::remove_dir_all(root);
    }
}

/// Every test binary's sandbox root is `<temp>/<SANDBOX_PREFIX><pid>`.
const SANDBOX_PREFIX: &str = "hrdr-test-sandbox-";

/// The file in a sandbox root, and in its IPC dir, that its process holds an
/// exclusive lock on for life.
const ALIVE_FILE: &str = ".alive";

/// How old a sandbox root or IPC dir with no [`ALIVE_FILE`] must be before a
/// sweep removes it: long enough that it cannot be a sibling binary still between
/// creating the dir and locking the file.
const UNLOCKED_SANDBOX_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// The lock that marks this process's sandbox as in use; never released while the
/// process runs, and released by the OS however the process ends.
static SANDBOX_ALIVE: std::sync::OnceLock<std::fs::File> = std::sync::OnceLock::new();

/// The same lock for this process's [`ipc_parent`]. On unix that directory is
/// named by pid alone, outside the sandbox root, so two sandboxes in different
/// temp dirs (the leak guard gives its child suite a private one) can map to the
/// same IPC dir when a pid is reused; the sweep removes it only once this is free.
static IPC_ALIVE: std::sync::OnceLock<std::fs::File> = std::sync::OnceLock::new();

/// Lock `root`'s [`ALIVE_FILE`] for the life of the process, keeping the handle
/// in `slot`.
///
/// The exit dtors cannot be the only cleanup: on Windows `std::process::exit` —
/// how libtest ends a binary with a failed test — calls `ExitProcess`, which runs
/// no `atexit` handler, and `dtor` registers through `atexit` there. So every
/// failing run used to leave its whole sandbox behind. A kernel lock is released
/// on any exit, which is what lets [`sweep_abandoned_sandboxes`] tell an
/// abandoned root from a live one.
///
/// The file is locked under a name no sweep opens and only then renamed into
/// place — the lock belongs to the open handle and survives the rename — so a
/// sibling binary's sweep can never take a live root's lock in the moment
/// between creating the file and locking it, which would both fail this ctor
/// and delete a running binary's sandbox.
fn hold_alive(root: &Path, slot: &std::sync::OnceLock<std::fs::File>) {
    let pending = root.join(".alive-pending");
    let file = std::fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&pending)
        .unwrap_or_else(|e| panic!("cannot create {}: {e}", pending.display()));
    file.try_lock()
        .unwrap_or_else(|e| panic!("cannot lock {}: {e}", pending.display()));
    let alive = root.join(ALIVE_FILE);
    std::fs::rename(&pending, &alive)
        .unwrap_or_else(|e| panic!("cannot publish {}: {e}", alive.display()));
    let _ = slot.set(file);
}

/// Remove sandbox roots their processes left behind, which a live process's
/// [`ALIVE_FILE`] lock rules out. A root with no such file predates it, or
/// belongs to a sibling binary that has not locked it yet, so it goes only once
/// older than [`UNLOCKED_SANDBOX_AGE`].
///
/// Best-effort, like the exit dtor it backs up: two binaries starting together
/// may race to remove the same root, and a leftover that resists removal is
/// retried by the next run rather than failing this one.
fn sweep_abandoned_sandboxes(own: &Path) {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix(SANDBOX_PREFIX))
            .and_then(|pid| pid.parse::<u32>().ok())
        else {
            continue;
        };
        if path == own || !sandbox_is_abandoned(&path) {
            continue;
        }
        let ipc = ipc_parent_for(&path, pid);
        if sandbox_is_abandoned(&ipc) {
            let _ = std::fs::remove_dir_all(ipc);
        }
        let _ = std::fs::remove_dir_all(&path);
    }
}

/// Whether nothing holds `root`, a sandbox root or its IPC dir — see
/// [`sweep_abandoned_sandboxes`].
fn sandbox_is_abandoned(root: &Path) -> bool {
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.join(ALIVE_FILE))
    {
        // Taking the lock proves its holder is gone; the handle is closed before
        // the caller removes the directory.
        Ok(file) => file.try_lock().is_ok(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => std::fs::metadata(root)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= UNLOCKED_SANDBOX_AGE),
        Err(_) => false,
    }
}

/// The parent of the suite's session-messaging discovery directory.
///
/// Unix sockets live in it, and a socket path is capped at about a hundred
/// bytes (`sun_path`). macOS's per-user temp dir is long enough that a socket
/// under the sandbox would not fit, so unix uses a short per-process `/tmp`
/// directory instead, removed at exit like the sandbox.
fn ipc_parent(root: &Path) -> PathBuf {
    ipc_parent_for(root, std::process::id())
}

/// [`ipc_parent`] for the process `pid` that owns `root`.
fn ipc_parent_for(root: &Path, pid: u32) -> PathBuf {
    if cfg!(unix) {
        PathBuf::from("/tmp").join(format!("hrdr-test-ipc-{pid}"))
    } else {
        root.join("runtime")
    }
}

/// A private temp dir inside this process's sandbox root rather than the system
/// temp dir — what a test hands to [`defer_tempdir`] should come from here, so
/// that a run whose exit dtors never ran leaves it where the next run's sweep
/// reclaims it (see `hold_alive`).
pub fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir_in(sandbox_root().join("tmp")).expect("a sandbox temp dir is creatable")
}

/// A private temp dir for a test that binds its own unix sockets: under this
/// process's IPC parent (see `ipc_parent`), whose path is short enough for a
/// socket under it to fit `sun_path` on macOS, and which the exit dtor and the
/// next run's sweep remove with the sandbox.
pub fn ipc_tempdir() -> tempfile::TempDir {
    // A short name: a session socket sits several components below it.
    tempfile::Builder::new()
        .prefix("t")
        .rand_bytes(4)
        .tempdir_in(ipc_parent(&sandbox_root()))
        .expect("an IPC temp dir is creatable")
}

/// A loopback server answering every request with `status` and the JSON `body`,
/// for as long as the test binary runs. Returns its `http://…/v1` base.
pub fn json_server(status: &'static str, body: &'static str) -> String {
    use std::io::{
        Read,
        Write,
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let base = format!(
        "http://{}/v1",
        listener.local_addr().expect("the bound address")
    );
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            // A `GET` arrives whole; only the answer matters.
            let _ = stream.read(&mut [0; 8192]);
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    base
}

/// Keep a test's private temp dir alive until the test binary exits.
///
/// The one place a `TempDir` legitimately outlives the test that created it: a
/// private XDG root — [`with_test_env`]'s, and the hrdr-tui e2e harness's
/// `DataHomeGuard` — and the wire-log test's latched log file can still be
/// resolved or written by a thread that outlives the test (an unguarded
/// sibling, or a save the app detached before its harness dropped), so the
/// directory must survive every thread in the binary. Handing the `TempDir`
/// here defers its drop to the exit dtor below instead of leaving the
/// directory on disk forever — the correctness window is the process, which is
/// exactly how long the registry holds it.
pub fn defer_tempdir(tmp: tempfile::TempDir) {
    DEFERRED_TEMP_DIRS
        .get_or_init(|| std::sync::Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(tmp);
}

/// Temp dirs that must outlive their creating test (see [`defer_tempdir`]),
/// held until the exit dtor drops them.
static DEFERRED_TEMP_DIRS: std::sync::OnceLock<std::sync::Mutex<Vec<tempfile::TempDir>>> =
    std::sync::OnceLock::new();

/// Hands a private root to [`defer_tempdir`] when dropped, including while
/// unwinding from a panicking test.
struct DeferOnDrop(Option<tempfile::TempDir>);

impl Drop for DeferOnDrop {
    fn drop(&mut self) {
        if let Some(tmp) = self.0.take() {
            defer_tempdir(tmp);
        }
    }
}

/// Restores an environment variable when dropped, including while unwinding from a
/// panicking test, so later tests resolve through the ctor's sandbox roots again
/// rather than a private root that belonged to a finished test.
struct RestoreEnv {
    name: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl Drop for RestoreEnv {
    fn drop(&mut self) {
        // SAFETY: the guard is created under `with_test_env`'s ENV_LOCK and drops
        // before the lock guard, so no other env-swapping helper can race it.
        unsafe {
            match &self.previous {
                Some(value) => std::env::set_var(self.name, value),
                None => std::env::remove_var(self.name),
            }
        }
    }
}

/// [`with_test_env`]'s lock.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Keep every [`with_test_env`] swap out while the guard lives, without swapping
/// anything: the roots stay the ones the ctor installed.
///
/// For a test about those roots themselves, or one that changes some other
/// variable under the same lock. A test that reads user state wants
/// [`with_test_env`], whose private root is also empty. The lock is not
/// reentrant: calling [`with_test_env`] while holding this deadlocks.
#[must_use = "the roots can be swapped again as soon as the guard drops"]
pub fn hold_test_env() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Run `f` with private `XDG_DATA_HOME` (`<tmp>/data`) and `XDG_CONFIG_HOME`
/// (`<tmp>/config`) — separate roots under a `tempfile` tempdir inside the
/// sandbox, matching the ctor's layout — restored afterwards, including when
/// `f` panics. ONE lock per test binary: the vars are process-global, so two
/// test modules in one binary each holding their own lock would swap them under
/// each other, which is exactly how hrdr-app's completion and sessions tests
/// raced and flaked (a sessions test's root appeared where the completion
/// test's sessions should have been). This lock serves the hrdr-app and
/// hrdr-agent test binaries (and this crate's own tests); hrdr-tui's e2e tests
/// hold their own `ENV_LOCK` in `crates/hrdr-tui/src/app/e2e.rs`.
/// `XDG_CONFIG_HOME` isolates the config dir too because `auth_file_path()`
/// resolves through it: without it, tests in one binary share `auth.json` and
/// leak malformed or seeded credentials into each other. `std::env::set_var` is
/// `unsafe` in edition 2024; the lock is held for the whole call so no other
/// env-swapping helper can race it.
///
/// Restored to what it was, never removed: the ctor's sandbox root is what every
/// later test in the binary relies on, and with the variable unset the data dir
/// falls back to `$HOME/.local/share` — which on Windows is the developer's real
/// profile, because `dirs` ignores the sandboxed `HOME` there.
///
/// The private root is not deleted when `f` returns: it goes to
/// [`defer_tempdir`]. The lock only binds tests that take it, and a sibling that
/// does not (one that records the last-used model, say) resolves its path
/// through whatever the variables hold at that instant — this root, while `f`
/// runs. Deleting the root then let that sibling's write re-create
/// `<tmp>/data/hrdr/…` after the drop, or land mid-`remove_dir_all` and stop it,
/// and the leak guard found the orphaned `data/` left in the temp dir.
pub fn with_test_env<R>(f: impl FnOnce(&tempfile::TempDir) -> R) -> R {
    let _lock = hold_test_env();
    let data_before = std::env::var_os("XDG_DATA_HOME");
    let config_before = std::env::var_os("XDG_CONFIG_HOME");
    // Declared before the restore guards so the variables are restored before the
    // root is handed to `defer_tempdir`. From the sandbox, as `defer_tempdir`
    // asks, so a run whose exit dtors never ran leaves it for the next sweep.
    let root = DeferOnDrop(Some(tempdir()));
    let tmp = root
        .0
        .as_ref()
        .expect("the root is held until the call ends");
    let data_dir = tmp.path().join("data");
    let config_dir = tmp.path().join("config");
    std::fs::create_dir_all(&data_dir).expect("a private data root is creatable");
    std::fs::create_dir_all(&config_dir).expect("a private config root is creatable");
    let _restore_data = RestoreEnv {
        name: "XDG_DATA_HOME",
        previous: data_before,
    };
    let _restore_config = RestoreEnv {
        name: "XDG_CONFIG_HOME",
        previous: config_before,
    };
    // SAFETY: ENV_LOCK is held for the whole call; the restore guards drop before
    // the lock, and no other env-swapping helper can race this.
    unsafe {
        std::env::set_var("XDG_DATA_HOME", &data_dir);
        std::env::set_var("XDG_CONFIG_HOME", &config_dir);
    }
    f(tmp)
}

/// Drop the deferred temp dirs at process exit: `TempDir::drop` removes the
/// directory, so what the tests kept alive until the last sibling finished is
/// reclaimed instead of accumulating in /tmp run after run.
#[dtor::dtor(unsafe)]
fn drop_deferred_temp_dirs() {
    let Some(reg) = DEFERRED_TEMP_DIRS.get() else {
        return;
    };
    let roots = match reg.lock() {
        Ok(mut r) => std::mem::take(&mut *r),
        Err(p) => std::mem::take(&mut *p.into_inner()),
    };
    // Dropping the Vec drops each `TempDir` (and its `remove_dir_all`).
    drop(roots);
}

/// The workspace root: the nearest directory, from the running package up,
/// whose `Cargo.toml` is a `[workspace]` manifest. Test binaries that walk the
/// whole workspace (crate inventory, duration-constant scan, the leak guard)
/// all derive it the same way.
///
/// Starts from the `CARGO_MANIFEST_DIR` cargo sets when it runs a test, not
/// this crate's compile-time one: cargo reuses a binary built from another
/// worktree sharing `CARGO_TARGET_DIR`, and a path baked in at compile time
/// then names that worktree. The compile-time path is the fallback for a
/// binary run by hand.
pub fn workspace_root() -> PathBuf {
    let start = std::env::var_os("CARGO_MANIFEST_DIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from);
    workspace_root_from(&start).expect("a test runs inside the hrdr workspace")
}

/// The nearest ancestor of `start` (itself included) holding a `[workspace]`
/// manifest.
fn workspace_root_from(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|dir| {
            std::fs::read_to_string(dir.join("Cargo.toml"))
                .is_ok_and(|manifest| manifest.lines().any(|line| line.trim() == "[workspace]"))
        })
        .map(Path::to_path_buf)
}

/// Every crate directory listed in the root manifest's `[workspace] members`.
///
/// Members only, deliberately — the workspace is what cargo builds, and a directory left
/// behind on disk by a removed crate is not part of it. Both workspace-walking rules
/// (`every_test_binary_is_sandboxed`, `duration_constant_names`) go through here so
/// neither can quietly disagree with the other about what "the workspace" means. A crate
/// outside it (`[workspace] exclude`) is never compiled or run by the workspace
/// `cargo test`, so no rule about test binaries or source conventions has anything to say
/// about it. The root manifest currently has no `exclude` key at all.
///
/// The flip side: a crate that is missing from `members` is not scanned. That is the same
/// condition as not being tested at all, so it costs no coverage — but it does mean adding
/// a crate to the workspace is what enrolls it here.
pub fn workspace_crates() -> Vec<PathBuf> {
    workspace_crates_in(&workspace_root())
}

/// [`workspace_crates`] for an arbitrary workspace root — what lets the rules that use it
/// be tested against a fixture workspace instead of only against this repo.
pub fn workspace_crates_in(root: &Path) -> Vec<PathBuf> {
    let manifest =
        std::fs::read_to_string(root.join("Cargo.toml")).expect("the root manifest is readable");
    let mut out: Vec<PathBuf> = workspace_members(&manifest)
        .into_iter()
        .map(|m| root.join(m))
        .filter(|dir| dir.join("Cargo.toml").is_file())
        .collect();
    assert!(!out.is_empty(), "the workspace has member crates");
    out.sort();
    out
}

/// The `members = [...]` paths from the workspace manifest.
///
/// A deliberately small parser instead of a toml dependency: the array is a flat list of
/// quoted relative paths, so every odd field of a split on `"` is one entry. Globs would
/// slip through unexpanded — the workspace does not use them, and a stray `*` in a path
/// simply fails the `Cargo.toml` existence filter above rather than scanning the wrong dir.
fn workspace_members(manifest: &str) -> Vec<String> {
    let after = manifest
        .split_once("members = [")
        .expect("the root manifest declares [workspace] members")
        .1;
    let list = after
        .split_once(']')
        .expect("the members array is closed")
        .0;
    list.split('"')
        .skip(1)
        .step_by(2)
        .map(String::from)
        .collect()
}

/// The throwaway root the ctor installed for this process.
///
/// Panics if the ctor did not run — which means this crate was not linked, and the test
/// asking is running against the developer's real files.
pub fn sandbox_root() -> PathBuf {
    std::env::var_os(SANDBOX_ENV).map(PathBuf::from).expect(
        "the hrdr-test-support ctor ran: `extern crate hrdr_test_support;` is in the crate root",
    )
}

/// The XDG roots as the ctor set them: `(data, config, cache)`.
///
/// What a test holding a *private* root of its own restores to when it releases it.
pub fn user_state_dirs() -> (PathBuf, PathBuf, PathBuf) {
    let root = sandbox_root();
    (root.join("data"), root.join("config"), root.join("cache"))
}

/// `$HOME` (`%USERPROFILE%` where `HOME` is unset) as it was before the sandbox replaced
/// it — the developer's real home.
///
/// For tests that assert a write did *not* land there. `None` when the environment had
/// neither to begin with (a bare CI container).
pub fn real_home() -> Option<PathBuf> {
    std::env::var_os(REAL_HOME_ENV)
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// Assert that `path` is inside this process's sandbox, and not under the real
/// home when the OS temp root itself is outside that home.
///
/// The shape of the promise this crate makes, spelled out for a test that wants to
/// check it: whatever hrdr resolved as a user-state path came from the sandbox.
pub fn assert_sandboxed(path: &Path) {
    let root = sandbox_root();
    assert!(
        path.starts_with(&root),
        "{} is outside the test sandbox {}",
        path.display(),
        root.display()
    );
    if let Some(real) = real_home()
        && !root.starts_with(&real)
    {
        assert!(
            !path.starts_with(&real),
            "{} is under the developer's real home {}",
            path.display(),
            real.display()
        );
    }
}

/// Whether a test should skip for want of a prerequisite (a shell, an
/// interpreter, a sandbox backend) — **never in CI**.
///
/// Locally a missing prerequisite is an environment fact, and failing on it says
/// nothing about the code. On a runner it is a broken environment, and the only
/// useful thing a test can do is fail: a skip that cannot tell those apart turns
/// an infrastructure failure into a green tick, which is worse than either. That
/// is how whole families of tests once reported "passed" on a platform where they
/// had exercised nothing.
///
/// Call it as `if skip_for_want_of("python", found) { return; }`.
pub fn skip_for_want_of(what: &str, present: bool) -> bool {
    if present {
        return false;
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "{what} is missing on a CI runner — that is a broken environment, not a \
         reason to report the test as passed"
    );
    eprintln!("skipping: {what} is not available on this machine");
    true
}

/// A relative path from directory `from_dir` to `target` — a `PATH` entry
/// spelled relative to `from_dir` — or `None` when the two share no common root
/// (a different Windows drive). Both must be absolute.
pub fn relative_path(from_dir: &Path, target: &Path) -> Option<PathBuf> {
    use std::path::Component;
    if !from_dir.is_absolute() || !target.is_absolute() {
        return None;
    }
    let from: Vec<Component<'_>> = from_dir.components().collect();
    let to: Vec<Component<'_>> = target.components().collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    if common == 0 {
        return None;
    }
    let mut relative = PathBuf::new();
    for component in &from[common..] {
        match component {
            Component::Normal(_) => relative.push(".."),
            _ => return None,
        }
    }
    for component in &to[common..] {
        match component {
            Component::Normal(part) => relative.push(part),
            _ => return None,
        }
    }
    if relative.as_os_str().is_empty() {
        relative.push(".");
    }
    Some(relative)
}

/// A working Python 3 interpreter, probed by running it (on Windows `python3`
/// can resolve to a Store alias that runs nothing). Skips locally, fails on CI.
///
/// Call it as `let Some(py) = probe_python() else { return; };`.
pub fn probe_python() -> Option<&'static str> {
    let found = ["python3", "python"].into_iter().find(|exe| {
        std::process::Command::new(exe)
            .arg("--version")
            .output()
            .is_ok_and(|o| {
                o.status.success() && String::from_utf8_lossy(&o.stdout).starts_with("Python 3")
            })
    });
    if skip_for_want_of("a Python 3 interpreter", found.is_some()) {
        return None;
    }
    found
}

/// Create a symlink at `link` pointing at `target` — relative targets resolve
/// against `link`'s directory, as the OS resolves them — and return whether it
/// was created. Windows makes a directory or a file link by the target's kind
/// (a missing target gets a file link) and refuses both without Developer Mode
/// or the create-symlink privilege; that refusal skips through
/// [`skip_for_want_of`], so a runner that ought to have the privilege fails
/// instead of passing having tested nothing.
///
/// For a link that points at itself, use [`looping_dir_symlink_or_skip`].
///
/// Call it as `if !symlink_or_skip(target, &link) { return; }`.
pub fn symlink_or_skip(target: &std::path::Path, link: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).expect("create symlink");
        true
    }
    #[cfg(windows)]
    {
        let resolved = link
            .parent()
            .map_or_else(|| target.to_path_buf(), |dir| dir.join(target));
        let created = if resolved.is_dir() {
            std::os::windows::fs::symlink_dir(target, link)
        } else {
            std::os::windows::fs::symlink_file(target, link)
        };
        finish_symlink(link, created)
    }
}

/// Create a directory symlink at `link` that points at itself, so reading it
/// reports a filesystem loop. [`symlink_or_skip`] would make a file link for
/// this target on Windows (it is not a directory yet), which reads as
/// not-a-directory rather than the loop; this always makes a directory link.
/// Shares [`symlink_or_skip`]'s privilege handling.
///
/// Call it as `if !looping_dir_symlink_or_skip(&link) { return; }`.
pub fn looping_dir_symlink_or_skip(link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(link, link).expect("create symlink");
        true
    }
    #[cfg(windows)]
    {
        finish_symlink(link, std::os::windows::fs::symlink_dir(link, link))
    }
}

#[cfg(windows)]
fn finish_symlink(link: &Path, created: std::io::Result<()>) -> bool {
    /// `ERROR_PRIVILEGE_NOT_HELD`: no Developer Mode, no privilege.
    const PRIVILEGE_NOT_HELD: i32 = 1314;
    match created {
        Ok(()) => true,
        Err(error) if error.raw_os_error() == Some(PRIVILEGE_NOT_HELD) => {
            !skip_for_want_of("the privilege to create symlinks", false)
        }
        Err(error) => panic!("create symlink {}: {error}", link.display()),
    }
}

/// Run `f` on a fresh thread and wait at most a minute for its answer: a test
/// that would hang on a blocking open fails instead of stopping the suite. The
/// limit is long because a loaded machine can take seconds to run the thread.
pub fn bounded_call<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(std::time::Duration::from_secs(60))
        .expect("a FIFO open must not block")
}

/// Create a FIFO at `path`, panicking on failure: the test row that uses it
/// must not silently drop when an external `mkfifo` cannot be made.
#[cfg(unix)]
pub fn mkfifo(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let cpath = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("path has no NUL");
    // SAFETY: `cpath` is a live NUL-terminated path and mkfifo has no other preconditions.
    let rc = unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) };
    assert_eq!(
        rc,
        0,
        "mkfifo {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
}

/// Start `cmd` with `SIGINT` at its default, for a test that sends it one.
///
/// A program is started with the signals ignored that its parent ignores. A shell
/// script does that to a command it puts behind `&`, so a test run started that
/// way passes it on through cargo and the test, and `kill -INT` does nothing.
#[cfg(unix)]
pub fn with_default_sigint(cmd: &mut std::process::Command) -> &mut std::process::Command {
    with_sigint(cmd, libc::SIG_DFL)
}

/// Start `cmd` with `SIGINT` ignored, as a shell starts a command behind `&`.
#[cfg(unix)]
pub fn with_ignored_sigint(cmd: &mut std::process::Command) -> &mut std::process::Command {
    with_sigint(cmd, libc::SIG_IGN)
}

#[cfg(unix)]
fn with_sigint(
    cmd: &mut std::process::Command,
    disposition: libc::sighandler_t,
) -> &mut std::process::Command {
    use std::os::unix::process::CommandExt as _;

    // SAFETY: the closure runs between fork and exec. It only calls `signal` and
    // reads `errno`, both async-signal-safe, and touches no memory of the parent.
    unsafe {
        cmd.pre_exec(move || {
            if libc::signal(libc::SIGINT, disposition) == libc::SIG_ERR {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    /// A session owner's socket is
    /// `<dir>/sessions/hrdr-ipc-<uid>/<pid>-<32 hex>`, and macOS caps it at 104
    /// bytes with `/tmp` spelled `/private/tmp`. Measured with five-digit pids.
    #[cfg(unix)]
    #[test]
    fn a_session_socket_under_an_ipc_tempdir_fits_macos_sun_path() {
        let dir = super::ipc_tempdir();
        let name = dir.path().file_name().expect("a named dir").len();
        let longest = "/private/tmp/hrdr-test-ipc-99999/".len()
            + name
            + "/sessions/hrdr-ipc-501/99999-".len()
            + 32;
        assert!(longest < 104, "{longest} bytes");
    }

    /// The private root outlives the call, inside the sandbox: a sibling test
    /// that resolved a path through the swapped variables while `f` ran may
    /// still write there afterwards, and a deleted root would be re-created in
    /// the temp dir by that write and never removed.
    #[test]
    fn with_test_env_keeps_its_root_until_the_binary_exits() {
        let root = super::with_test_env(|tmp| tmp.path().to_path_buf());
        assert!(root.is_dir(), "{} was deleted on return", root.display());
        assert!(
            root.starts_with(super::sandbox_root()),
            "{} is outside the sandbox {}",
            root.display(),
            super::sandbox_root().display()
        );
    }

    /// The root is found from wherever the walk starts, by its `[workspace]`
    /// manifest — a member's own manifest, which only inherits from it, is
    /// passed over.
    #[test]
    fn the_workspace_root_is_the_nearest_workspace_manifest() {
        let (root, member) = fake_workspace();
        assert_eq!(
            super::workspace_root_from(&member).as_deref(),
            Some(root.path())
        );
        assert_eq!(
            super::workspace_root(),
            super::workspace_root_from(Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap(),
            "this checkout's own root, found the same way"
        );
    }

    /// The walk starts from the `CARGO_MANIFEST_DIR` cargo sets at run time, not
    /// the one compiled in — the case of a binary built in another worktree and
    /// reused here. A child run of this binary is handed a fake member's dir.
    #[test]
    fn the_workspace_root_follows_the_run_time_manifest_dir() {
        let (root, member) = fake_workspace();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::workspace_root_child",
                "--ignored",
                "--nocapture",
            ])
            .env("CARGO_MANIFEST_DIR", &member)
            .env("HRDR_EXPECTED_WORKSPACE_ROOT", root.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "the child test ran: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[test]
    #[ignore = "child of the_workspace_root_follows_the_run_time_manifest_dir"]
    fn workspace_root_child() {
        let expected = std::env::var_os("HRDR_EXPECTED_WORKSPACE_ROOT").unwrap();
        assert_eq!(super::workspace_root(), Path::new(&expected));
    }

    /// A workspace root holding one member, whose manifest only inherits.
    fn fake_workspace() -> (tempfile::TempDir, std::path::PathBuf) {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("Cargo.toml"),
            "[workspace]\nmembers = []\n",
        )
        .unwrap();
        let member = root.path().join("crates").join("one");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(
            member.join("Cargo.toml"),
            "[package]\nname = \"one\"\nversion.workspace = true\n",
        )
        .unwrap();
        (root, member)
    }

    /// A sandbox is reclaimed only once nothing holds its liveness lock, so a
    /// sweep never removes a running binary's root — this process's own
    /// included — and does remove one whose process ended without its dtors.
    #[test]
    fn only_an_unheld_sandbox_is_abandoned() {
        assert!(
            !super::sandbox_is_abandoned(&super::sandbox_root()),
            "this process holds its own sandbox"
        );

        let root = tempfile::tempdir().unwrap();
        let alive = std::fs::File::create(root.path().join(super::ALIVE_FILE)).unwrap();
        alive.try_lock().unwrap();
        assert!(
            !super::sandbox_is_abandoned(root.path()),
            "a held lock means a live owner"
        );
        drop(alive);
        assert!(
            super::sandbox_is_abandoned(root.path()),
            "a released lock means the owner is gone"
        );

        let unlocked = tempfile::tempdir().unwrap();
        assert!(
            !super::sandbox_is_abandoned(unlocked.path()),
            "a fresh root with no liveness file may be a sibling still starting"
        );
    }

    /// On unix the IPC dir is named by pid alone, so a sweep that finds an
    /// abandoned sandbox with this process's pid in another temp dir must still
    /// see this process's IPC dir as live.
    #[test]
    fn a_running_binary_holds_its_ipc_dir() {
        let ipc = super::ipc_parent(&super::sandbox_root());
        // Present, so the verdict is the lock's and not a young dir's grace period.
        assert!(
            ipc.join(super::ALIVE_FILE).is_file(),
            "the IPC dir is marked"
        );
        assert!(
            !super::sandbox_is_abandoned(&ipc),
            "this process holds its own IPC dir"
        );
    }
}
