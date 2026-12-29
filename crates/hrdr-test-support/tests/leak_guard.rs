//! The check that would have caught this bug three years ago: run the WHOLE suite with
//! `$HOME` and every XDG root pointed at an empty sentinel directory, and fail if a
//! single byte lands in it.
//!
//! Layer 1 (the ctor in `hrdr-test-support`) makes a leak impossible for any test that
//! links it. This is the proof that nothing slipped the net — a doctest, a `tests/*.rs`
//! that lost its `extern crate` line, a future crate added to the workspace without the
//! dev-dependency. Whatever wrote to the sentinel is named in the failure.
//!
//! It shells out to `cargo test`, so it must not run itself: `HRDR_LEAK_GUARD` gates it,
//! and the child has that variable removed. Locally:
//!
//! ```sh
//! HRDR_LEAK_GUARD=1 cargo test -p hrdr-test-support --test leak_guard -- --nocapture
//! ```
//!
//! CI runs that command with `--locked` added on every push to `main`, `v*` tag
//! and `workflow_dispatch`, as a step of the `linux`, `windows` and `macos` jobs.

extern crate hrdr_test_support;

use std::path::{
    Path,
    PathBuf,
};
use std::process::Command;

/// Set this to arm the guard. Absent (a plain `cargo test`), the test is a no-op — the
/// suite must not spend a full second build inside itself, and must never recurse.
const GATE: &str = "HRDR_LEAK_GUARD";

#[test]
fn no_test_in_the_workspace_writes_real_user_state() {
    if std::env::var_os(GATE).is_none() {
        eprintln!(
            "leak guard idle: set {GATE}=1 to run the workspace suite against a sentinel $HOME"
        );
        return;
    }

    let root = hrdr_test_support::workspace_root();
    let sentinel = std::env::temp_dir().join(format!("hrdr-leak-sentinel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&sentinel);
    std::fs::create_dir_all(&sentinel).expect("a sentinel dir is creatable");
    // The child's own temp dir. The machine-wide one is shared with every other suite
    // running at the same time (another worktree's gate, another session's tests), whose
    // live `tempfile` dirs would read as this suite's leaks.
    let child_tmp = std::env::temp_dir().join(format!("hrdr-leak-tmp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&child_tmp);
    std::fs::create_dir_all(&child_tmp).expect("a private temp dir is creatable");

    let mut cmd = Command::new(env!("CARGO"));
    cmd.current_dir(&root)
        .args(["test", "--workspace", "--all-features", "--no-fail-fast"])
        // The child IS the suite. It must not arm the guard again.
        .env_remove(GATE)
        // Every root a test could resolve user state through, aimed at the sentinel. A
        // test binary's ctor overrides all of these with its own sandbox in the temp
        // dir — which is the point: what reaches the sentinel is what the ctor did not
        // cover.
        .env("HOME", &sentinel)
        .env("USERPROFILE", &sentinel)
        .env("XDG_CONFIG_HOME", &sentinel)
        .env("XDG_DATA_HOME", &sentinel)
        .env("XDG_STATE_HOME", &sentinel)
        .env("XDG_CACHE_HOME", &sentinel)
        // ...but cargo and rustup resolve THEIR homes from `$HOME` too, and would
        // re-download the registry and the toolchain into the sentinel — a leak that is
        // not hrdr's. Pin them to the real ones.
        .env("CARGO_HOME", tool_home("CARGO_HOME", ".cargo"))
        .env("RUSTUP_HOME", tool_home("RUSTUP_HOME", ".rustup"))
        // `std::env::temp_dir()` — and through it `tempfile` and each binary's sandbox
        // root — reads `TMPDIR` on unix and `TMP`, then `TEMP`, on Windows.
        .env("TMPDIR", &child_tmp)
        .env("TMP", &child_tmp)
        .env("TEMP", &child_tmp);

    // The temp dir: the sentinel above only sees writes under `$HOME` and the XDG roots.
    // The suite used to leak `tempfile` dirs into `temp_dir()` too — a dropped
    // `TempDir` whose directory a background writer re-created, then the e2e
    // harness's kept private roots and the wire-log test's latched file, which
    // now go through `defer_tempdir`'s exit dtor. Count tempfile dirs in the child's
    // private temp dir before and after the suite; a NEW one is a leak this sentinel
    // cannot see.
    let tmp_before = tmp_dirs(&child_tmp);
    let status = cmd.status().expect("cargo test is runnable");
    let tmp_after = tmp_dirs(&child_tmp);

    let written = files_under(&sentinel);
    let _ = std::fs::remove_dir_all(&sentinel);

    // Described before the private temp dir goes: what a leaked dir holds names its test.
    let new_tmp: Vec<String> = tmp_after
        .iter()
        .filter(|p| !tmp_before.contains(p))
        .map(|p| format!("  {}  [{}]", p.display(), sample_entries(p)))
        .collect();
    let _ = std::fs::remove_dir_all(&child_tmp);

    assert!(
        written.is_empty(),
        "A TEST WROTE THE USER'S REAL STATE.\n\
         The suite ran with $HOME and every XDG root pointed at {}, and these files \
         appeared in it — on a developer's machine they would have landed in their real \
         home:\n{}\n\n\
         Fix: the test's binary is missing the sandbox ctor. A crate needs\n    \
         #[cfg(test)] extern crate hrdr_test_support;\nin its crate root (plus \
         `hrdr-test-support.workspace = true` under [dev-dependencies]); a tests/*.rs \
         binary needs the same line without the `cfg`. A doctest cannot link it at all — \
         a doctest must not touch user state.",
        sentinel.display(),
        written
            .iter()
            .map(|p| format!("  {}", p.display()))
            .collect::<Vec<_>>()
            .join("\n")
    );

    assert!(
        new_tmp.is_empty(),
        "A TEST LEAKED TEMPFILE DIRS INTO THE TEMP DIR.\n\
         The suite ran with its temp dir pointed at {}, and these `tempfile` directories \
         appeared there and were never removed — the exit dtor of \
         `hrdr_test_support::defer_tempdir` should have reclaimed them:\n{}\n\n\
         Fix: a directory that must outlive the test that created it (a private XDG \
         root sibling tests resolve into, a latched log file) goes through \
         `defer_tempdir`; anything else outliving its test is a leak.",
        child_tmp.display(),
        new_tmp.join("\n")
    );

    // Checked after the leak assertions on purpose: a failing suite must not hide a leak.
    assert!(
        status.success(),
        "the workspace suite failed under the guard"
    );
}

/// `$CARGO_HOME` / `$RUSTUP_HOME` as they really are — from the environment, else from
/// the developer's real home, which the ctor stashed before it moved `$HOME`.
fn tool_home(var: &str, fallback: &str) -> PathBuf {
    if let Some(v) = std::env::var_os(var).filter(|v| !v.is_empty()) {
        return PathBuf::from(v);
    }
    hrdr_test_support::real_home()
        .map(|h| h.join(fallback))
        .unwrap_or_else(|| PathBuf::from(fallback))
}

/// A few entry names from inside a leaked directory — `tempfile` names say nothing,
/// and what a directory holds is what names the test that made it.
fn sample_entries(dir: &Path) -> String {
    const SAMPLE: usize = 4;
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names.truncate(SAMPLE);
    names.join(", ")
}

/// Every path under `dir`, recursively — files *and* directories. An empty
/// `sessions/tmp-1234/` the suite left behind is a leak too: 3,179 of those is how this
/// was noticed.
fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p.clone());
            }
            out.push(p);
        }
    }
    out.sort();
    out
}

/// Every `tempfile::tempdir()` directory directly under `root` that still
/// holds content — the `.tmpXXXXXX` naming tempfile uses, with at least one
/// entry. Empty `.tmp*` dirs are rustc build artifacts (one per compilation,
/// left behind in TMPDIR, verified empty after the build) and are not leaks;
/// every hrdr leak this guard exists for held real state (`hrdr/sessions/…`,
/// `wire.log`). Each binary's `hrdr-test-sandbox-*` root is deliberately not
/// matched: it has its own lifecycle.
fn tmp_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(".tmp"))
                && p.read_dir()
                    .map(|mut d| d.next().is_some())
                    .unwrap_or(false)
        })
        .collect();
    out.sort();
    out
}
