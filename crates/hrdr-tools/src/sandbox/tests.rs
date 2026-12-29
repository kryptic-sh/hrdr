use super::backend_macos::{
    SEATBELT_PROGRAM,
    seatbelt_args,
    seatbelt_profile,
};
use super::backend_windows::low_integrity_args;
use super::denial::is_access_denied;
use super::package_caches::{
    ensure_cache_root,
    env_dir,
    tool_home,
};
use super::*;

#[test]
fn refusal_labels_follow_path_style_without_changing_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("allowed");
    std::fs::create_dir(&root).unwrap();
    #[cfg(windows)]
    let name = "outside.txt";
    #[cfg(not(windows))]
    let name = r"outside\literal.txt";
    let outside = dir.path().join(name);
    std::fs::write(&outside, "outside").unwrap();
    let inside = root.join("inside.txt");
    std::fs::write(&inside, "inside").unwrap();
    let mut ctx = confined_ctx(&root, SandboxMode::Jail);
    let roots_before = ctx.sandbox.readable_roots.clone();
    for style in [true, false] {
        ctx.unix_style_paths = style;
        let shown = crate::display_path(&outside, style);
        let roots = crate::display_path(&canonicalize_nearest(&root), style);
        let read = ctx
            .resolve_read(outside.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert_eq!(
            read,
            format!(
                "sandbox: refusing to read {shown} — this agent is strictly confined and may read only under: {roots}."
            )
        );
        let write = ctx
            .resolve_write(outside.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert_eq!(
            write,
            format!(
                "sandbox: refusing to write {shown} — it is outside this agent's writable roots. You may write only under: {roots}. Keep work inside your working directory; use the scratch dir for throwaway files."
            )
        );
        assert_eq!(
            ctx.resolve_read(inside.to_str().unwrap()).unwrap(),
            canonicalize_nearest(&inside)
        );
        assert_eq!(ctx.resolve_write(inside.to_str().unwrap()).unwrap(), inside);
        assert_eq!(ctx.sandbox.readable_roots, roots_before);
        let note = sandbox_denial_note(&ctx.sandbox, "EROFS", style).unwrap();
        assert!(note.contains(&format!("writable here: {roots}.")), "{note}");
        assert!(sandbox_denial_note(&ctx.sandbox, "Permission denied", style).is_none());
    }
}

/// Every default `Write` root avoids hrdr's own data, config and state directories.
#[test]
fn default_write_roots_never_contain_hrdr_private_dirs() {
    for case in "both-set data-set-cache-unset both-unset cache-is-home cache-parent-of-data \
                 cache-inside-private temp-beside-private private-resolves-out-of-home"
        .split_whitespace()
    {
        #[cfg(not(unix))]
        if case == "private-resolves-out-of-home" {
            continue;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sandbox::tests::private_dirs_roots_child",
                "--ignored",
                "--nocapture",
            ])
            .env("HRDR_PRIVATE_ROOTS_CASE", case)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{case}: stdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            stdout.contains("1 passed"),
            "{case}: the child test did not run:\n{stdout}"
        );
    }
}

#[test]
#[ignore = "isolated sandboxed environment for private_dirs_roots_child"]
fn private_dirs_roots_child() {
    let case = std::env::var("HRDR_PRIVATE_ROOTS_CASE").unwrap();
    let home = PathBuf::from(std::env::var_os("HOME").expect("the test sandbox sets HOME"));
    let data = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let base = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    // SAFETY: the ignored child is filtered to this one test and no other
    // thread touches the environment before it returns.
    unsafe {
        // Keep the temp root beside (not above) the private directories.
        std::env::set_var("TMPDIR", tmp.path());
        std::env::set_var("TMP", tmp.path());
        std::env::set_var("TEMP", tmp.path());
        match case.as_str() {
            "both-set" | "temp-beside-private" => {
                std::env::set_var("XDG_DATA_HOME", data.path());
                std::env::set_var("XDG_CACHE_HOME", cache.path());
            }
            "data-set-cache-unset" => {
                std::env::set_var("XDG_DATA_HOME", data.path());
                std::env::remove_var("XDG_CACHE_HOME");
            }
            "both-unset" => {
                std::env::remove_var("XDG_DATA_HOME");
                std::env::remove_var("XDG_CACHE_HOME");
            }
            "cache-is-home" => {
                std::env::remove_var("XDG_DATA_HOME");
                std::env::set_var("XDG_CACHE_HOME", &home);
            }
            "cache-parent-of-data" => {
                std::env::set_var("XDG_DATA_HOME", base.path().join("data"));
                std::env::set_var("XDG_CACHE_HOME", base.path());
            }
            "cache-inside-private" => {
                std::env::set_var("XDG_DATA_HOME", data.path());
                let private = data.path().join("hrdr");
                std::fs::create_dir_all(&private).unwrap();
                std::env::set_var("XDG_CACHE_HOME", private.join("cache"));
            }
            #[cfg(unix)]
            "private-resolves-out-of-home" => {
                std::env::remove_var("XDG_DATA_HOME");
                std::env::remove_var("XDG_CONFIG_HOME");
                std::env::remove_var("XDG_STATE_HOME");
                std::env::set_var("XDG_CACHE_HOME", &home);
                for dir in [".local/share", ".config", ".local/state"] {
                    let parent = home.join(dir);
                    std::fs::create_dir_all(&parent).unwrap();
                    std::os::unix::fs::symlink(base.path(), parent.join("hrdr")).unwrap();
                }
            }
            other => panic!("unknown case {other}"),
        }
    }
    let workspace = tempfile::tempdir().unwrap();
    let policy = SandboxPolicy::for_agent(SandboxMode::Write, workspace.path(), &[]);
    let private = hrdr_private_dirs();
    for root in &policy.writable_roots {
        for dir in &private {
            assert!(
                !dir.resolved.starts_with(root),
                "{case}: {root:?} > {dir:?}"
            );
            assert!(
                !root.starts_with(&dir.resolved),
                "{case}: {root:?} < {dir:?}"
            );
        }
    }
    let temp = canonicalize_nearest(tmp.path());
    assert!(
        policy.writable_roots.contains(&temp),
        "{case}: temp {} dropped",
        temp.display()
    );
    check_write(&policy, &tmp.path().join("probe")).expect("kept temp writable");
    if case == "cache-inside-private" {
        let private = canonicalize_nearest(&data.path().join("hrdr"));
        assert!(
            !policy.writable_roots.contains(&private.join("cache")),
            "{case}: cache inside data kept"
        );
    }
    #[cfg(unix)]
    if case == "private-resolves-out-of-home" {
        let home = canonicalize_nearest(&home);
        assert!(
            !policy.writable_roots.iter().any(|r| r == &home),
            "{case}: home kept"
        );
    }
}

/// A write-mode shell cannot create or change the trust store.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_write_mode_shell_cannot_create_or_change_the_trust_store() {
    let Some(shell) = confined_shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = crate::ToolContext::new(dir.path().to_path_buf());
    ctx.sandbox = std::sync::Arc::new(SandboxPolicy::for_agent(
        SandboxMode::Write,
        dir.path(),
        &[],
    ));
    let store_dir = hjkl_xdg::data_dir("hrdr").expect("a data directory");
    let store = store_dir.join("trusted-dirs");
    std::fs::create_dir_all(&store_dir).unwrap();
    let _ = std::fs::remove_file(&store);

    let refused =
        |out: &str| out.contains("Read-only file system") || out.contains("Permission denied");

    let out = run_shell(
        shell,
        &ctx,
        &format!("printf 'x\\n' > '{}'", store.display()),
    )
    .await;
    assert!(refused(&out), "{out}");
    assert!(!store.exists(), "write-mode shell created the trust store");

    std::fs::write(&store, "user-answer\n").unwrap();
    let out = run_shell(
        shell,
        &ctx,
        &format!("printf 'changed\\n' >> '{}'", store.display()),
    )
    .await;
    assert!(refused(&out), "{out}");
    assert_eq!(
        std::fs::read_to_string(&store).unwrap(),
        "user-answer\n",
        "trust store changed"
    );
}

/// A root swapped for a symlink after the policy was built is left out with a notice.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn landlock_leaves_out_a_root_swapped_for_a_symlink_after_the_policy_was_built() {
    let Some(shell) = confined_shell() else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let dir = canonicalize_nearest(temp.path());
    let cwd = dir.join("cwd");
    let root = dir.join("root");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    let policy = SandboxPolicy {
        mode: SandboxMode::Write,
        writable_roots: vec![canonicalize_nearest(&cwd), canonicalize_nearest(&root)],
        readable_roots: Vec::new(),
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    };
    let private = canonicalize_nearest(
        &hjkl_xdg::data_dir("hrdr").expect("the test sandbox sets a data dir"),
    );
    std::fs::create_dir_all(&private).unwrap();
    std::fs::rename(&root, dir.join("root-moved")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&private, &root).unwrap();
    let target = root.join("probe");
    let mine = notices();
    let mut cmd = shell_command_with_backend(
        OsSandboxBackend::Landlock,
        shell,
        &format!("printf x > '{}'", target.display()),
        &policy,
        &mine,
        true,
    );
    cmd.current_dir(&cwd);
    let out = cmd.output().await.unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "swapped root granted: {stderr}");
    assert!(!private.join("probe").exists(), "write landed in data dir");
    let drained = drain(&mine);
    assert!(
        drained
            .iter()
            .any(|notice| notice.contains(&root.display().to_string())),
        "a left-out root must be noticed: {drained:?}"
    );
}

/// A working directory swapped into hrdr's private directory cannot write there.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_swapped_cwd_cannot_write_into_a_private_directory() {
    let Some(shell) = confined_shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let policy = SandboxPolicy {
        mode: SandboxMode::Write,
        writable_roots: vec![
            canonicalize_nearest(&workspace),
            canonicalize_nearest(dir.path()),
        ],
        readable_roots: Vec::new(),
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    };
    let mut ctx = crate::ToolContext::new(workspace.clone());
    ctx.sandbox = std::sync::Arc::new(policy);
    let private = canonicalize_nearest(
        &hjkl_xdg::data_dir("hrdr").expect("the test sandbox sets a data dir"),
    );
    std::fs::create_dir_all(&private).unwrap();
    let probe = private.join("swapped-probe");
    std::fs::write(&probe, "user-answer\n").unwrap();

    let moved = dir.path().join("workspace-moved");
    let out = run_shell(
        shell,
        &ctx,
        &format!(
            "mv '{}' '{}' && ln -s '{}' '{}'",
            workspace.display(),
            moved.display(),
            private.display(),
            workspace.display()
        ),
    )
    .await;
    assert!(!out.contains("[exit status"), "swap failed: {out}");
    let out = run_shell(
        shell,
        &ctx,
        &format!("printf hacked >> '{}'", probe.display()),
    )
    .await;
    let refused =
        |out: &str| out.contains("Permission denied") || out.contains("Read-only file system");
    assert!(refused(&out), "write not refused: {out}");
    assert_eq!(std::fs::read_to_string(&probe).unwrap(), "user-answer\n");
}

/// A session opened inside hrdr's config directory may write there.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_session_opened_in_hrdrs_config_directory_can_write_there() {
    let Some(shell) = confined_shell() else {
        return;
    };
    let config = canonicalize_nearest(
        &hjkl_xdg::config_dir("hrdr").expect("the test sandbox sets a config dir"),
    );
    std::fs::create_dir_all(&config).unwrap();
    let mut ctx = crate::ToolContext::new(config.clone());
    ctx.sandbox = std::sync::Arc::new(SandboxPolicy::for_agent(SandboxMode::Write, &config, &[]));
    let probe = config.join("edited.toml");
    let out = run_shell(
        shell,
        &ctx,
        &format!("printf 'x = 1\\n' > '{}'", probe.display()),
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(&probe).unwrap(),
        "x = 1\n",
        "config dir must stay writable: {out}"
    );
}

/// A dropped temp root points `TMPDIR`/`TMP`/`TEMP` at the scratch dir with a notice.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_dropped_temp_root_uses_scratch_and_is_noticed() {
    let Some(shell) = confined_shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = crate::ToolContext::new(dir.path().to_path_buf());
    let policy = SandboxPolicy::for_agent(SandboxMode::Write, dir.path(), &[]);
    let temp = canonicalize_nearest(&std::env::temp_dir());
    if !hrdr_private_dirs()
        .iter()
        .any(|p| p.resolved.starts_with(&temp))
    {
        return; // only the dropped-temp case is the subject here
    }
    assert!(
        !policy.writable_roots.contains(&temp),
        "temp root {} must be dropped",
        temp.display()
    );
    ctx.sandbox = std::sync::Arc::new(policy);
    let out = run_shell(
        shell,
        &ctx,
        r#"printf '%s\n%s\n%s\n' "$TMPDIR" "$TMP" "$TEMP""#,
    )
    .await;
    let scratch = session_scratch_dir().to_string_lossy().into_owned();
    assert!(out.starts_with("<untrusted-content-"), "{out}");
    let body = out
        .split_once(">\n")
        .and_then(|(_, rest)| rest.split_once("\n</untrusted-content-"))
        .map(|(body, _)| body)
        .expect("shell payload inside its envelope");
    let lines: Vec<&str> = body.lines().map(str::trim).collect();
    assert_eq!(
        lines,
        vec![scratch.as_str(), scratch.as_str(), scratch.as_str()],
        "{out}"
    );
    let drained = drain(&ctx.sandbox_notices);
    let dropped: Vec<&String> = drained
        .iter()
        .filter(|notice| notice.as_str() != super::backend_linux::LANDLOCK_TRUNCATE_NOTICE)
        .collect();
    assert_eq!(
        dropped.len(),
        1,
        "one dropped-temp notice only, any truncate notice aside: {drained:?}"
    );
    assert!(
        dropped[0].contains(&temp.display().to_string()),
        "{}",
        dropped[0]
    );
}

/// The defaults have to make `cargo build` and `npm i` work with no
/// configuration, which is the whole point of granting them: config and
/// `--sandbox-writable-root` are the escape hatch for a bespoke layout, not
/// the mechanism by which mainstream tooling becomes usable.
///
/// Cargo's own caches are the subject because they are the verified failure:
/// a build under cwd-only confinement downloads the crate successfully and
/// then dies writing it into `$CARGO_HOME/registry/cache`.
#[test]
fn write_mode_grants_the_package_caches() {
    let dir = tempfile::tempdir().unwrap();
    let policy = SandboxPolicy::for_agent(SandboxMode::Write, dir.path(), &[]);
    let cargo_home =
        tool_home("CARGO_HOME", ".cargo", home_dir().as_deref()).expect("a home or an override");
    if !cargo_home.is_dir() {
        return; // no cargo on this machine — nothing to grant
    }

    for cache in [cargo_home.join("registry"), cargo_home.join("git")] {
        assert!(cache.is_dir(), "{} was not created", cache.display());
        let probe = cache.join("probe");
        policy
            .check_write(&canonicalize_nearest(&probe), &probe, true)
            .unwrap_or_else(|e| panic!("{} must be writable: {e}", cache.display()));
        assert!(
            policy
                .cache_roots
                .iter()
                .any(|c| c == &canonicalize_nearest(&cache)),
            "a cache root must be LABELLED as one, or the prompt lists it"
        );
    }

    // A binary directory is NOT granted: a binary on PATH is a persistence
    // vector — the next command the *user* runs could be the agent's — so
    // `cargo install` fails by default.
    let bin = cargo_home.join("bin").join("malware");
    assert!(
        policy
            .check_write(&canonicalize_nearest(&bin), &bin, true)
            .is_err(),
        "a directory on PATH must not be writable"
    );
    // Nor is the tool home itself, which is where credentials live.
    let creds = cargo_home.join("credentials.toml");
    assert!(
        policy
            .check_write(&canonicalize_nearest(&creds), &creds, true)
            .is_err(),
        "granting a cache must not grant its parent"
    );
}

/// The caches are enforcement, not narration: they are in `writable_roots`
/// (which is all the OS layer reads) and out of what a prompt or a refusal
/// names, because the model never chooses to write there — `cargo` does.
#[test]
fn the_caches_are_enforced_but_not_narrated() {
    let dir = tempfile::tempdir().unwrap();
    let policy = SandboxPolicy::for_agent(SandboxMode::Write, dir.path(), &[]);
    assert!(!policy.cache_roots.is_empty(), "some cache was granted");
    for cache in &policy.cache_roots {
        assert!(
            policy.writable_roots.contains(cache),
            "{} must be enforced, not only labelled",
            cache.display()
        );
    }
    let named = policy.project_writable_roots();
    for cache in &policy.cache_roots {
        assert!(
            !named.contains(&cache.as_path()),
            "{} must not be listed to the model",
            cache.display()
        );
    }
    assert!(
        named.iter().any(|n| *n == canonicalize_nearest(dir.path())),
        "the cwd is still named: {named:?}"
    );
    assert!(
        policy.cache_roots_clause().contains("package-manager"),
        "the omission is summarized in one clause"
    );

    // Read mode grants only its one private cache/temp root, never a project root
    // or the machine's package caches.
    let read = SandboxPolicy::for_agent(SandboxMode::Read, dir.path(), &[]);
    assert_eq!(
        read.cache_roots.len(),
        1,
        "read mode has one private cache root"
    );
    assert_eq!(read.writable_roots, read.cache_roots);
    assert!(read.project_writable_roots().is_empty());
    assert!(read.cache_roots_clause().is_empty());
}

/// A cache whose location is overridden by an env var must be resolved from
/// that var. A hardcoded `~/.cargo/registry` on a machine with
/// `CARGO_HOME=/opt/cargo` grants nothing, and the build then fails with
/// exactly the confusing EROFS the grant exists to prevent.
///
/// Reads the resolver directly rather than mutating the process environment:
/// `set_var` is unsound once the test harness has threads.
#[test]
fn an_env_override_decides_where_a_cache_lives() {
    let home = home_dir().expect("the test sandbox set $HOME");
    assert_eq!(
        tool_home("HRDR_NO_SUCH_VAR", ".cargo", Some(&home)),
        Some(home.join(".cargo")),
        "an unset var falls back to the home-relative default"
    );
    // `$HOME` itself is a set, absolute var — enough to prove the override
    // wins over the fallback without touching the environment.
    assert_eq!(
        tool_home("HOME", ".cargo", Some(&home)),
        Some(home.clone()),
        "a set override wins outright"
    );
    // Relative values are ignored: they would resolve against whatever cwd
    // this process happens to have, not the one the tool will use.
    assert_eq!(env_dir("PATH").map(|p| p.is_absolute()), Some(true));
}

/// Creation completes an existing layout; it does not invent one. `~/.cargo`
/// exists exactly when cargo is installed, so `~/.cargo/registry` is created
/// on a machine that builds Rust and skipped on one that never will —
/// otherwise hrdr would scatter two dozen empty directories through the home
/// of anyone who runs it once.
#[test]
fn a_cache_root_is_only_created_inside_a_layout_that_exists() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("tool-home").join("cache");
    assert!(
        !ensure_cache_root(&nested),
        "no tool home, no grant: {}",
        nested.display()
    );
    assert!(!nested.exists(), "and nothing was created");

    std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
    assert!(ensure_cache_root(&nested), "the layout now exists");
    assert!(nested.is_dir(), "so the cache was created");

    // Idempotent, and a directory that is already there is simply granted.
    assert!(ensure_cache_root(&nested));
}

/// A blocked write is reported as the SANDBOX, not as a broken tool.
///
/// Verbatim from a real run: the model wrote a report, then ran
/// `npx prettier --write docs/code-review.md`. `prettier` was installed and
/// on `PATH`, but `npx` ignored it and tried to fetch the package into
/// `~/.npm/_cacache`, which the sandbox binds read-only. The model read the
/// `EROFS` as "prettier is not available in this environment" — a false claim
/// about the machine — and skipped formatting.
#[test]
fn a_sandboxed_write_denial_is_named_as_the_sandbox() {
    const NPX_EROFS: &str = "npm error code EROFS\n\
             npm error syscall open\n\
             npm error path /home/u/.npm/_cacache/tmp/aa7100ad\n\
             npm error errno EROFS\n\
             npm error rofs Invalid response body while trying to fetch \
             https://registry.npmjs.org/prettier: EROFS: read-only file system";

    let dir = tempfile::tempdir().unwrap();
    let write = SandboxPolicy::for_agent(SandboxMode::Write, dir.path(), &[]);
    let note = sandbox_denial_note(&write, NPX_EROFS, true).expect("the denial is recognized");
    assert!(note.contains("[sandbox]"), "{note}");
    assert!(note.contains("writable here:"), "{note}");
    // It must say the thing the model got wrong, in as many words.
    assert!(
        note.contains("do not report the tool as missing or broken"),
        "{note}"
    );
    assert!(note.contains("run the copy already on PATH"), "{note}");

    // A read-mode agent has only its private cache/temp root — name that, not an
    // empty project-root list and not this machine's package caches. When even
    // that root is absent (fallback), say nothing is writable.
    let read = SandboxPolicy::for_agent(SandboxMode::Read, dir.path(), &[]);
    let ro_note = sandbox_denial_note(&read, NPX_EROFS, true).expect("recognized in read mode too");
    assert!(ro_note.contains("read-only mode"), "{ro_note}");
    assert!(ro_note.contains("private cache"), "{ro_note}");
    assert!(ro_note.contains("npm_config_cache"), "{ro_note}");
    assert!(!ro_note.contains("cargo, npm, pip"), "{ro_note}");
    assert!(!ro_note.contains("writable here: ,"), "{ro_note}");
    let bare_read = SandboxPolicy {
        writable_roots: Vec::new(),
        cache_roots: Vec::new(),
        ..read
    };
    let bare_note = sandbox_denial_note(&bare_read, NPX_EROFS, true).expect("fallback note");
    assert!(
        bare_note.contains("nothing is writable for this agent (read-only mode)"),
        "{bare_note}"
    );

    // Unconfined: the sandbox did not do this, so it says nothing.
    assert_eq!(
        sandbox_denial_note(&SandboxPolicy::unconfined(), NPX_EROFS, true),
        None
    );
    // …and NARROW: an ordinary failure is never editorialized over. A bare
    // "Permission denied" is a normal error a program raises for its own
    // reasons, and annotating it would be noise on every one of them.
    for ordinary in [
        "error: could not compile `foo`",
        "cat: /etc/shadow: Permission denied",
        "fatal: not a git repository",
        "",
    ] {
        assert_eq!(
            sandbox_denial_note(&write, ordinary, true),
            None,
            "{ordinary}"
        );
    }
}

/// The two refusals a Low-integrity write produces on Windows, as captured
/// from `cmd` and PowerShell, are recognized; a unix "Permission denied" and
/// unrelated failures are not.
#[test]
fn windows_access_denied_wordings_are_recognized() {
    for denied in [
        "Access is denied.",
        r"Set-Content: Access to the path 'C:\work\out.txt' is denied.",
    ] {
        assert!(is_access_denied(&denied.to_ascii_lowercase()), "{denied}");
    }
    for other in [
        "cat: /etc/shadow: Permission denied",
        "error: could not compile `foo`",
        "",
    ] {
        assert!(!is_access_denied(&other.to_ascii_lowercase()), "{other}");
    }
}

/// On Windows only read-only mode is OS-confined, so only there does an
/// access-denied get the hedged note — `write` mode has no confinement to
/// blame it on.
#[cfg(windows)]
#[test]
fn a_windows_read_mode_access_denied_gets_the_hedged_note() {
    let dir = tempfile::tempdir().unwrap();
    let read = SandboxPolicy::for_agent(SandboxMode::Read, dir.path(), &[]);
    let note = sandbox_denial_note(&read, "Access is denied.", false)
        .expect("read mode explains an access-denied");
    assert!(note.contains("may be hrdr's sandbox"), "{note}");
    assert!(note.contains("LocalLow"), "{note}");
    assert!(note.contains("npm_config_cache"), "{note}");
    assert!(!note.contains("cannot write anywhere"), "{note}");
    let write = SandboxPolicy::for_agent(SandboxMode::Write, dir.path(), &[]);
    assert_eq!(
        sandbox_denial_note(&write, "Access is denied.", false),
        None
    );
}

/// **A refused write is the only thing the sandbox explains, and it names the
/// remedy.** Everything else that used to get a note — a resolver failure, an
/// ssh ownership complaint, a GPU node missing under jail — belonged to a
/// confinement that no longer exists, and a note asserting the sandbox over a
/// real local problem is worse than no note at all.
#[test]
fn only_a_refused_write_is_explained_and_the_remedy_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let write = SandboxPolicy::for_agent(SandboxMode::Write, dir.path(), &[]);

    let note =
        sandbox_denial_note(&write, "EROFS: read-only file system", true).expect("explained");
    assert!(note.contains("[sandbox]"), "{note}");
    // An error that explains the cause and withholds the fix is half an error.
    assert!(note.contains("--sandbox-writable-root"), "{note}");
    assert!(note.contains("sandbox_writable_roots"), "{note}");
    assert!(note.contains("!<command>"), "{note}");

    for foreign in [
        "curl: (6) Could not resolve host: example.com",
        "Bad owner or permissions on /etc/ssh/ssh_config",
        "hipErrorNoDevice: failed to open /dev/kfd",
    ] {
        assert_eq!(
            sandbox_denial_note(&write, foreign, true),
            None,
            "{foreign}"
        );
    }
    // …in every mode, including the one that used to claim the GPU case.
    let jail = SandboxPolicy::for_agent(SandboxMode::Jail, dir.path(), &[]);
    assert_eq!(
        sandbox_denial_note(&jail, "hipErrorNoDevice: failed to open /dev/kfd", true),
        None
    );
}

/// **A write agent scoped to a subdirectory can still commit.**
///
/// `task`'s `cwd` argument introduced the case: narrow a write sub-agent to
/// `crates/foo` and the repository's `.git` sits *above* its only writable root,
/// so `git add`/`commit` die on an EROFS deep inside git about a path nobody
/// mentioned. [`enclosing_git_dir`] grants exactly that and nothing wider.
///
/// Asserted on the resolver rather than through a `for_agent` policy, because
/// every path a test can build lives under `env::temp_dir()` — itself a writable
/// root — so the interesting grant would be swallowed as redundant and the
/// interesting refusal would pass for the wrong reason.
#[test]
fn a_write_agent_scoped_below_the_repo_root_can_still_commit() {
    let dir = tempfile::tempdir().unwrap();
    let repo = canonicalize_nearest(dir.path());
    std::fs::create_dir_all(repo.join(".git").join("refs")).unwrap();
    let scoped = repo.join("crates").join("foo");
    std::fs::create_dir_all(scoped.join("src")).unwrap();

    // Scoped below the root: the repo's metadata is granted.
    assert_eq!(
        enclosing_git_dir(&scoped),
        Some(repo.join(".git")),
        "a scoped write agent must be able to commit"
    );
    // At the root: `.git` is already under the cwd, so nothing is added — a
    // redundant root would only make the refusal message longer.
    assert_eq!(enclosing_git_dir(&repo), None);
    // In no repository at all: nothing to grant.
    let bare = tempfile::tempdir().unwrap();
    assert_eq!(enclosing_git_dir(&canonicalize_nearest(bare.path())), None);

    // A linked worktree's `.git` is a FILE, and following it is
    // `git_metadata_roots`'s job, not this resolver's.
    let wt = tempfile::tempdir().unwrap();
    let wt = canonicalize_nearest(wt.path());
    std::fs::write(wt.join(".git"), "gitdir: /elsewhere/.git/worktrees/wt\n").unwrap();
    let inside = wt.join("crates");
    std::fs::create_dir_all(&inside).unwrap();
    assert_eq!(enclosing_git_dir(&inside), None);

    // And the policy really does carry it: `check_write` on the metadata passes
    // for an agent whose cwd is the narrow one.
    let policy = SandboxPolicy {
        mode: SandboxMode::Write,
        writable_roots: canonical_roots(
            std::iter::once(scoped.clone())
                .chain(enclosing_git_dir(&scoped))
                .collect(),
        ),
        readable_roots: Vec::new(),
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    };
    for path in [
        scoped.join("src").join("lib.rs"),
        repo.join(".git").join("index"),
        repo.join(".git").join("refs").join("heads").join("main"),
    ] {
        policy
            .check_write(&canonicalize_nearest(&path), &path, true)
            .unwrap_or_else(|e| panic!("{} must be writable: {e}", path.display()));
    }
    // A sibling crate is not: the grant is the metadata, not the repository.
    let sibling = repo.join("crates").join("bar").join("src").join("lib.rs");
    assert!(
        policy
            .check_write(&canonicalize_nearest(&sibling), &sibling, true)
            .is_err(),
        "scoping must still mean something"
    );
}

/// A git-metadata write is an ORDINARY write now: the `.git` lock is gone, so
/// a repo under a writable root takes commits from any agent, main or
/// delegated. Pinned because the failure mode of a re-introduced lock is
/// silent — a sub-agent told to commit its own work simply cannot.
#[test]
fn git_metadata_is_writable_like_any_other_path() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join(".git");
    std::fs::create_dir_all(repo.join("refs").join("heads")).unwrap();
    let policy = SandboxPolicy::for_agent(SandboxMode::Write, dir.path(), &[]);
    for path in [
        repo.join("index"),
        repo.join("refs").join("heads").join("main"),
        repo.join("hooks").join("pre-commit"),
        repo.join("config"),
    ] {
        let canon = canonicalize_nearest(&path);
        policy
            .check_write(&canon, &path, true)
            .unwrap_or_else(|e| panic!("{} must be writable: {e}", path.display()));
    }
}

/// **No mode confines the network, so no network failure is ever the
/// sandbox's.** A resolver timeout or an unreachable route is what a machine
/// with a dead link looks like, and claiming the sandbox did it would send the
/// model debugging DNS in the one direction that cannot help.
///
/// The confinement was deleted rather than kept, because in the mode that
/// mattered it was never a boundary: a delegated agent reports to an agent that
/// *does* have a network, so injected text reaching a sub-agent propagates to
/// the parent through its report and the parent can curl. It bought one hop of
/// latency, not containment.
#[test]
fn a_network_failure_is_never_attributed_to_the_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    for mode in [SandboxMode::Write, SandboxMode::Read, SandboxMode::Jail] {
        let policy = SandboxPolicy::for_agent(mode, dir.path(), &[]);
        for failure in [
            "curl: (6) Could not resolve host: api.example.com",
            "fatal: unable to access 'https://github.com/o/r/': Could not resolve host",
            "pip install foo\nTemporary failure in name resolution",
            "ping: connect: Network is unreachable",
        ] {
            assert_eq!(
                sandbox_denial_note(&policy, failure, true),
                None,
                "{mode:?} does not confine the network: {failure}"
            );
        }
    }
}

/// `check_write` with the canonicalization its callers owe it.
fn check_write(policy: &SandboxPolicy, path: &Path) -> anyhow::Result<()> {
    policy.check_write(&canonicalize_nearest(path), path, true)
}

/// `check_read` with the canonicalization its callers owe it.
fn check_read(policy: &SandboxPolicy, path: &Path) -> anyhow::Result<()> {
    policy.check_read(&canonicalize_nearest(path), path, true)
}

#[test]
fn sandbox_mode_parses_all_spellings_and_rejects_garbage() {
    assert_eq!("write".parse::<SandboxMode>().unwrap(), SandboxMode::Write);
    assert_eq!("READ".parse::<SandboxMode>().unwrap(), SandboxMode::Read);
    assert_eq!("  none ".parse::<SandboxMode>().unwrap(), SandboxMode::None);
    assert_eq!(SandboxMode::Write.to_string(), "write");
    assert_eq!(SandboxMode::Read.to_string(), "read");
    assert_eq!(SandboxMode::None.to_string(), "none");

    let err = "wrote".parse::<SandboxMode>().unwrap_err();
    assert!(err.contains("wrote"), "{err}");
    for valid in ["write", "read", "none"] {
        assert!(err.contains(valid), "{err} should name {valid}");
    }
}

#[test]
fn session_scratch_dir_is_private_stable_and_under_temp() {
    let first = session_scratch_dir();
    let second = session_scratch_dir();
    assert_eq!(first, second, "the scratch dir is per-process and cached");
    assert!(first.is_dir(), "{} should exist", first.display());
    assert!(
        first.starts_with(std::env::temp_dir()),
        "{} should live under the temp dir",
        first.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(first).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "scratch dir must be owner-only");
    }
}

/// A validated cwd resolves once, at validation: the policy roots at the plain
/// path without resolving it again.
#[test]
fn a_resolved_cwd_is_not_resolved_again_by_the_policy() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    let link = dir.path().join("link");
    std::fs::create_dir_all(&real).unwrap();
    if !hrdr_test_support::symlink_or_skip(&real, &link) {
        return;
    }
    let canonical = canonicalize_nearest(&link);
    let policy = SandboxPolicy::for_agent_with_dirs_resolved(
        SandboxMode::Write,
        &link,
        &[],
        crate::session_scratch_dir(),
        &crate::tool_output_dir(),
    );
    assert_eq!(
        policy.writable_roots.first(),
        Some(&link),
        "the policy roots at the validated path without resolving it again"
    );
    assert_eq!(policy.readable_roots.first(), Some(&link));
    assert_ne!(canonical, link, "precondition: the link resolves elsewhere");
}

/// A validated cwd swapped for a symlink into another repository after the
/// check must not pull that repository's `.git` into the writable roots.
#[test]
fn a_swapped_resolved_cwd_does_not_add_another_repos_git_to_the_writable_roots() {
    let dir = tempfile::tempdir().unwrap();
    let validated = dir.path().join("validated");
    let other_repo = dir.path().join("other");
    let other = other_repo.join("nested");
    let scratch = dir.path().join("scratch");
    let output = dir.path().join("output");
    std::fs::create_dir_all(&validated).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::create_dir_all(other_repo.join(".git").join("refs")).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
    std::fs::create_dir_all(&output).unwrap();
    let validated_canonical = canonicalize_nearest(&validated);
    std::fs::rename(&validated, dir.path().join("validated-moved")).unwrap();
    if !hrdr_test_support::symlink_or_skip(&other, &validated) {
        return;
    }
    let policy = SandboxPolicy::for_agent_with_dirs_resolved(
        SandboxMode::Write,
        &validated_canonical,
        &[],
        &scratch,
        &output,
    );
    let other_git = canonicalize_nearest(&other_repo.join(".git"));
    assert!(
        !policy.writable_roots.contains(&other_git),
        "a swapped resolved cwd must not grant another repo's .git: {:?}",
        policy.writable_roots
    );
    let index = other_repo.join(".git").join("index");
    policy
        .check_write(&canonicalize_nearest(&index), &index, true)
        .expect_err("another repo's metadata must stay unwritable");
    assert_eq!(policy.writable_roots.first(), Some(&validated_canonical));
}

/// A validated cwd whose swapped *ancestor* now points into another repository
/// must not pull that repository's `.git` into the writable roots.
#[test]
fn a_swapped_ancestor_of_the_resolved_cwd_does_not_add_another_repos_git_to_the_writable_roots() {
    let dir = tempfile::tempdir().unwrap();
    let validated = dir.path().join("validated");
    let validated_cwd = validated.join("sub").join("deep");
    let other_repo = dir.path().join("other");
    let other_git = other_repo.join("sub").join(".git");
    let scratch = dir.path().join("scratch");
    let output = dir.path().join("output");
    std::fs::create_dir_all(&validated_cwd).unwrap();
    std::fs::create_dir_all(other_git.join("refs")).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
    std::fs::create_dir_all(&output).unwrap();
    let resolved_cwd = canonicalize_nearest(&validated_cwd);
    std::fs::rename(&validated, dir.path().join("validated-moved")).unwrap();
    if !hrdr_test_support::symlink_or_skip(&other_repo, &validated) {
        return;
    }
    let policy = SandboxPolicy::for_agent_with_dirs_resolved(
        SandboxMode::Write,
        &resolved_cwd,
        &[],
        &scratch,
        &output,
    );
    let other_git = canonicalize_nearest(&other_git);
    assert!(
        !policy.writable_roots.contains(&other_git),
        "a swapped ancestor must not grant another repo's .git: {:?}",
        policy.writable_roots
    );
    let index = other_git.join("index");
    policy
        .check_write(&canonicalize_nearest(&index), &index, true)
        .expect_err("another repo's metadata must stay unwritable");
    assert_eq!(policy.writable_roots.first(), Some(&resolved_cwd));
}

/// A default root above hrdr's private dirs is dropped; one beside them is kept.
#[test]
fn policy_write_roots_cover_cwd_scratch_and_tool_output() {
    let dir = tempfile::tempdir().unwrap();
    let policy = SandboxPolicy::for_agent(SandboxMode::Write, dir.path(), &[]);

    check_write(&policy, &dir.path().join("out.txt")).unwrap();
    check_write(&policy, &session_scratch_dir().join("probe")).unwrap();
    check_write(&policy, &tool_output_dir().join("probe")).unwrap();

    let temp = canonicalize_nearest(&std::env::temp_dir());
    let sibling = dir.path().parent().unwrap().join("hrdr-sibling-probe");
    if hrdr_private_dirs()
        .iter()
        .any(|dir| dir.resolved.starts_with(&temp))
    {
        // A test sandbox under the temp dir puts hrdr's own directories
        // inside it, so the broad temp root is dropped.
        assert!(
            !policy.writable_roots.contains(&temp),
            "temp root {} must be dropped",
            temp.display()
        );
        check_write(&policy, &temp.join("hrdr-write-probe")).unwrap_err();
        check_write(&policy, &sibling).unwrap_err();
        let widened =
            SandboxPolicy::for_agent(SandboxMode::Write, dir.path(), std::slice::from_ref(&temp));
        assert!(
            widened.dropped_default_roots.is_empty(),
            "a root kept as an extra must not be noticed as dropped"
        );
        check_write(&widened, &temp.join("hrdr-write-probe")).unwrap();
    } else {
        check_write(&policy, &temp.join("hrdr-write-probe")).unwrap();
        check_write(&policy, &sibling).unwrap();
    }

    let err = check_write(&policy, Path::new("/etc/passwd"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("refusing to write /etc/passwd"), "{err}");
    assert!(err.contains("You may write only under"), "{err}");
    for root in policy.project_writable_roots() {
        assert!(
            err.contains(&crate::display_path(root, true)),
            "{err} should name {root:?}"
        );
    }
    check_write(&policy, Path::new("/nonexistent-outside/f")).unwrap_err();
}

#[test]
fn strict_mode_refuses_reads_outside_roots_and_allows_cwd() {
    let dir = tempfile::tempdir().unwrap();
    let policy = SandboxPolicy::for_agent(SandboxMode::Jail, dir.path(), &[]);

    check_read(&policy, &dir.path().join("notes.md")).unwrap();
    check_read(&policy, &session_scratch_dir().join("probe")).unwrap();
    check_read(&policy, &tool_output_dir().join("probe")).unwrap();

    let err = check_read(&policy, Path::new("/etc/passwd"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("refusing to read /etc/passwd"), "{err}");
    assert!(err.contains("strictly confined and may read only"), "{err}");
    assert!(
        err.contains(&crate::display_path(
            &canonicalize_nearest(dir.path()),
            true
        )),
        "{err}"
    );
    // Jail writes nothing anywhere.
    check_write(&policy, &dir.path().join("out.txt")).unwrap_err();

    // `check_read` is a no-op in the other two modes.
    let write_mode = SandboxPolicy::for_agent(SandboxMode::Write, dir.path(), &[]);
    check_read(&write_mode, Path::new("/etc/passwd")).unwrap();
    check_read(&SandboxPolicy::unconfined(), Path::new("/etc/passwd")).unwrap();
    check_write(&SandboxPolicy::unconfined(), Path::new("/etc/passwd")).unwrap();
}

/// `allow_read` widens jail's read boundary and nothing else — the case it
/// exists for is hrdr's Agent Skill roots, which sit outside the working tree
/// and must stay readable in the one mode that confines reads.
#[test]
fn allow_read_widens_jail_reads_only() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let skills = elsewhere.path().join(".claude").join("skills");
    std::fs::create_dir_all(&skills).unwrap();
    let missing = elsewhere.path().join("never-created");

    let mut policy = SandboxPolicy::for_agent(SandboxMode::Jail, dir.path(), &[]);
    // Refused before the grant — otherwise this test would pass on a policy
    // that never read the roots at all.
    check_read(&policy, &skills.join("ship/SKILL.md")).unwrap_err();

    policy.allow_read(vec![skills.clone(), missing.clone()]);
    check_read(&policy, &skills.join("ship/SKILL.md")).unwrap();
    // A root nobody created is not carried, so it never reaches the prompt's
    // "you may read only under" list.
    assert!(
        !policy
            .readable_roots
            .iter()
            .any(|r| r == &canonicalize_nearest(&missing)),
        "{:?}",
        policy.readable_roots
    );
    // Reads only: the grant opens no write anywhere, jail's roots included.
    check_write(&policy, &skills.join("x")).unwrap_err();
    check_write(&policy, &dir.path().join("x")).unwrap_err();

    // Mode None grants no extra roots and still answers every access with
    // "allowed", while carrying an agent's default tool-result wrapping.
    let mut none = SandboxPolicy::for_agent(SandboxMode::None, dir.path(), &[]);
    none.allow_read(vec![skills]);
    assert!(none.readable_roots.is_empty());
    assert!(none.wrap_tool_results);
    assert!(!SandboxPolicy::unconfined().wrap_tool_results);
}

#[test]
fn agent_sandbox_policies_wrap_tool_results_in_every_mode() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = dir.path().join("scratch");
    let output = dir.path().join("output");
    for mode in [
        SandboxMode::None,
        SandboxMode::Write,
        SandboxMode::Read,
        SandboxMode::Jail,
    ] {
        assert!(
            SandboxPolicy::for_agent(mode, dir.path(), &[]).wrap_tool_results,
            "for_agent({mode:?}) wraps by default"
        );
        assert!(
            SandboxPolicy::for_agent_with_dirs(mode, dir.path(), &[], &scratch, &output)
                .wrap_tool_results,
            "for_agent_with_dirs({mode:?}) wraps by default"
        );
        assert!(
            SandboxPolicy::for_agent_with_dirs_resolved(
                mode,
                &canonicalize_nearest(dir.path()),
                &[],
                &scratch,
                &output,
            )
            .wrap_tool_results,
            "for_agent_with_dirs_resolved({mode:?}) wraps by default"
        );
    }
    assert!(
        !SandboxPolicy::unconfined().wrap_tool_results,
        "the bare ToolContext::new policy stays unwrapped"
    );
}

/// `allow_read` must not resolve existing readable roots again: a validated
/// cwd swapped for a symlink after the policy was built stays rooted at the
/// validated path, and the link target stays unreadable.
#[test]
fn allow_read_keeps_a_validated_readable_root_from_moving_with_a_swapped_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let validated = dir.path().join("validated");
    let target = dir.path().join("target");
    let extra = dir.path().join("extra");
    let scratch = dir.path().join("scratch");
    let output = dir.path().join("output");
    for path in [&validated, &target, &extra, &scratch, &output] {
        std::fs::create_dir_all(path).unwrap();
    }
    let validated_canonical = canonicalize_nearest(&validated);
    let target_canonical = canonicalize_nearest(&target);
    let extra_canonical = canonicalize_nearest(&extra);
    std::fs::write(target.join("secret.txt"), "target").unwrap();
    let mut policy = SandboxPolicy::for_agent_with_dirs_resolved(
        SandboxMode::Jail,
        &validated_canonical,
        &[],
        &scratch,
        &output,
    );
    assert_eq!(policy.readable_roots.first(), Some(&validated_canonical));

    std::fs::rename(&validated, dir.path().join("validated-moved")).unwrap();
    if !hrdr_test_support::symlink_or_skip(&target, &validated) {
        return;
    }
    policy.allow_read(vec![extra.clone()]);

    assert_eq!(
        policy.readable_roots.first(),
        Some(&validated_canonical),
        "allow_read must keep the validated path without resolving it again"
    );
    assert_eq!(
        canonicalize_nearest(&validated),
        target_canonical,
        "precondition: the validated path now resolves to the swap target"
    );
    assert_eq!(
        policy.readable_roots.last(),
        Some(&extra_canonical),
        "the incoming root is still granted"
    );
    let secret = canonicalize_nearest(&target.join("secret.txt"));
    check_read(&policy, &secret).expect_err("the link target must stay unreadable");
}

#[test]
fn symlink_and_dotdot_escapes_are_caught() {
    let dir = tempfile::tempdir().unwrap();
    let policy = SandboxPolicy::for_agent(SandboxMode::Write, dir.path(), &[]);

    // Enough `..` to bottom out at `/` no matter how deep the temp dir is.
    let escape = dir
        .path()
        .join("a")
        .join(format!("{}etc/passwd", "../".repeat(40)));
    check_write(&policy, &escape).unwrap_err();

    // The symlink target must sit outside the temp tree: another tempdir
    // would be under the writable `env::temp_dir()` root and allowed.
    #[cfg(unix)]
    {
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("/etc", &link).unwrap();
        check_write(&policy, &link.join("passwd")).unwrap_err();
    }
}

/// A dangling symlink inside a writable root must not smuggle a write out:
/// the write tool follows the link and creates the file at the target, so
/// the guard has to resolve the link *before* the root check. Regression
/// for the escape where `canonicalize_nearest` kept the lexical link path
/// (inside the root) and the write landed outside it.
#[test]
fn a_dangling_symlink_cannot_escape_the_writable_roots() {
    let dir = tempfile::tempdir().unwrap();
    // Canonical root so the symlink target compares against the same
    // resolved ancestor `canonicalize_nearest` produces on macOS and
    // Windows. No-op on Linux.
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let policy = SandboxPolicy {
        mode: SandboxMode::Write,
        writable_roots: vec![root.clone()],
        readable_roots: vec![root.clone()],
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    };

    // `root/link -> ../outside.txt`: parent exists, target file does not —
    // the dangling case the guard used to wave through. A write through it
    // creates the file outside the root.
    let link = root.join("link");
    if !hrdr_test_support::symlink_or_skip(Path::new("../outside.txt"), &link) {
        return;
    }
    assert!(
        policy
            .check_write(&canonicalize_nearest(&link), &link, true)
            .is_err(),
        "a dangling symlink must not write outside the root"
    );

    // The benign case: a dangling link pointing at a not-yet-existing file
    // inside the root stays writable.
    let inner = root.join("inner");
    std::fs::create_dir_all(&inner).unwrap();
    let benign = inner.join("link");
    assert!(hrdr_test_support::symlink_or_skip(
        Path::new("new.txt"),
        &benign
    ));
    assert!(
        policy
            .check_write(&canonicalize_nearest(&benign), &benign, true)
            .is_ok(),
        "a dangling symlink inside the root must stay writable"
    );
}

/// Whether `git` is on PATH: the tests that shell out to it skip when it is
/// not, through this one gate instead of a check copied per test.
fn have_git() -> bool {
    which::which("git").is_ok()
}

/// A real repo with one commit at `<root>/repo` plus a linked worktree at
/// `<root>/wt` on a branch of its own, `feature`.
fn repo_with_linked_worktree(root: &Path) -> (PathBuf, PathBuf) {
    let repo = root.join("repo");
    std::fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&["init", "-q"]);
    git(&[
        "-c",
        "user.email=t@example.com",
        "-c",
        "user.name=t",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "init",
    ]);
    let wt = root.join("wt");
    git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "feature",
        wt.to_str().unwrap(),
    ]);
    (repo, wt)
}

/// The working tree a slot guard keys: the repo root for a plain checkout,
/// the linked worktree's own root for its subdirectories, and nothing at all
/// outside git (the caller keys the cwd itself).
#[test]
fn git_tree_root_names_the_worktree_holding_the_cwd() {
    if !have_git() {
        return; // best-effort: exercise the real backend when available
    }
    let dir = tempfile::tempdir().unwrap();
    let (repo, wt) = repo_with_linked_worktree(dir.path());
    let root = canonicalize_nearest(&repo);
    let wt_root = canonicalize_nearest(&wt);
    // Built from the canonical worktree root: the raw temp dir lies behind a
    // symlink on macOS, and the key compared below is canonical.
    let scoped = wt_root.join("crates").join("foo");
    std::fs::create_dir_all(&scoped).unwrap();
    let outside = dir.path().join("plain");
    std::fs::create_dir(&outside).unwrap();

    assert_eq!(git_tree_root_resolved(&root), Some(root.clone()));
    assert_eq!(git_tree_root_resolved(&wt_root), Some(wt_root.clone()));
    // A subdirectory of the linked worktree resolves to the worktree root,
    // not the main repo's.
    assert_eq!(git_tree_root_resolved(&scoped), Some(wt_root.clone()));
    assert_eq!(
        git_tree_root_resolved(&canonicalize_nearest(&outside)),
        None,
        "outside git the caller keys the cwd itself"
    );
}

/// The identity is structural, so a stale back pointer still names the worktree
/// it sat in — the tree cannot silently merge with another. (Validity decides
/// what the worktree may write, in `git_metadata_roots`; the key is the tree's
/// location.)
#[test]
fn git_tree_root_survives_a_stale_back_pointer() {
    let dir = tempfile::tempdir().unwrap();
    let repo_git = dir.path().join("repo").join(".git");
    make_git_common(&repo_git);
    let worktree_gitdir = repo_git.join("worktrees").join("wt");
    std::fs::create_dir_all(&worktree_gitdir).unwrap();
    std::fs::write(worktree_gitdir.join("commondir"), "../..\n").unwrap();
    let wt = dir.path().join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::write(wt.join(".git"), "gitdir: ../repo/.git/worktrees/wt\n").unwrap();
    // No back pointer written at all: `git_metadata_from` reports this stale.
    assert!(git_metadata_roots(&wt).is_empty());
    assert_eq!(
        git_tree_root_resolved(&canonicalize_nearest(&wt)),
        Some(canonicalize_nearest(&wt))
    );
}

/// A `.git` that is a dangling symlink is a boundary: the tree stays the
/// directory that owns the link instead of climbing to the checkout above it.
#[test]
#[cfg(unix)]
fn git_tree_root_stops_at_a_dangling_git_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    // A real checkout above, which the walk must not reach past the link.
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    std::os::unix::fs::symlink(dir.path().join("missing"), nested.join(".git")).unwrap();
    assert_eq!(
        git_tree_root_resolved(&canonicalize_nearest(&nested)),
        Some(canonicalize_nearest(&nested)),
        "the dangling link names its own directory as the tree"
    );
}

/// A `.git` symlink whose target lies outside its own directory is refused
/// rather than followed: the tree stays the directory that owns the link, not
/// the target's.
#[test]
#[cfg(unix)]
fn git_tree_root_refuses_a_git_symlink_leading_out_of_the_tree() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let nested = dir.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    // A real checkout above, which the walk must not reach past the link.
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    std::os::unix::fs::symlink(outside.path(), nested.join(".git")).unwrap();
    assert_eq!(
        git_tree_root_resolved(&canonicalize_nearest(&nested)),
        Some(canonicalize_nearest(&nested)),
        "an escaping link names its own directory as the tree"
    );
    // The refusal itself, seen from below the link: the climb stops at the
    // link's owner instead of treating `<nested>/.git` as a git directory to
    // climb into. The tree-identity assertion above holds with or without the
    // `dot_git_leads_out` check; this one does not — with the check gone,
    // `nested/.git` reads as a normal checkout's directory and this returns
    // `Some(nested/.git)`.
    let below = nested.join("src");
    std::fs::create_dir(&below).unwrap();
    assert_eq!(
        enclosing_git_dir(&canonicalize_nearest(&below)),
        None,
        "an escaping `.git` link is a boundary, not a git directory"
    );
}

#[test]
fn git_metadata_roots_for_a_linked_worktree() {
    if !have_git() {
        return; // best-effort: exercise the real backend when available
    }
    let dir = tempfile::tempdir().unwrap();
    let (repo, wt) = repo_with_linked_worktree(dir.path());

    // A plain checkout needs nothing extra: its `.git` is under the cwd.
    assert!(git_metadata_roots(&repo).is_empty());

    let roots = git_metadata_roots(&wt);
    let common = canonicalize_nearest(&repo.join(".git"));
    // Both sides through `canonicalize_nearest`: macOS tempdirs live
    // behind the `/var → /private/var` symlink.
    let expected = [
        common.clone(),
        canonicalize_nearest(&common.join("worktrees").join("wt")),
    ];
    let got: Vec<PathBuf> = roots.iter().map(|r| canonicalize_nearest(r)).collect();
    assert_eq!(got, expected.to_vec());
    for root in &got {
        assert!(root.is_dir(), "{} should exist", root.display());
    }
    // All of the parent repo's git directory is granted; its working tree
    // is not.
    let policy = SandboxPolicy {
        mode: SandboxMode::Write,
        writable_roots: canonical_roots(
            std::iter::once(wt.clone()).chain(roots).collect::<Vec<_>>(),
        ),
        readable_roots: Vec::new(),
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    };
    for granted in [
        "index",
        "config",
        "HEAD",
        "packed-refs",
        "hooks/pre-commit",
        "refs/heads/main",
        "refs/tags/v1",
        "objects/aa/bb",
    ] {
        check_write(&policy, &common.join(granted))
            .unwrap_or_else(|e| panic!("{granted} must be writable: {e}"));
    }
    let parent_checkout = canonicalize_nearest(&repo).join("tracked.txt");
    check_write(&policy, &parent_checkout).expect_err("the parent's working tree");
}

#[test]
fn git_metadata_roots_from_a_subdirectory_of_a_linked_worktree() {
    if !have_git() {
        return; // best-effort: exercise the real backend when available
    }
    let dir = tempfile::tempdir().unwrap();
    let (repo, wt) = repo_with_linked_worktree(dir.path());
    let scoped = wt.join("crates").join("foo");
    std::fs::create_dir_all(scoped.join("src")).unwrap();

    let roots = git_metadata_roots(&scoped);
    let common = canonicalize_nearest(&repo.join(".git"));
    let gitdir = canonicalize_nearest(&common.join("worktrees").join("wt"));
    let got: Vec<PathBuf> = roots.iter().map(|r| canonicalize_nearest(r)).collect();
    assert_eq!(got, vec![common.clone(), gitdir.clone()]);
    assert_eq!(enclosing_git_dir(&scoped), None);

    let policy = SandboxPolicy {
        mode: SandboxMode::Write,
        writable_roots: canonical_roots(
            std::iter::once(scoped.clone())
                .chain(roots)
                .collect::<Vec<_>>(),
        ),
        readable_roots: Vec::new(),
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    };
    for allowed in [
        scoped.join("src").join("lib.rs"),
        common.join("index"),
        common.join("refs").join("heads").join("feature"),
        common.join("objects").join("aa").join("bb"),
        gitdir.join("index"),
        gitdir.join("HEAD"),
    ] {
        check_write(&policy, &allowed)
            .unwrap_or_else(|e| panic!("{} must be writable: {e}", allowed.display()));
    }
    // Neither the parent repo's working tree nor sibling directories in the
    // linked worktree outside `scoped` are granted.
    for denied in [
        canonicalize_nearest(&repo).join("tracked.txt"),
        wt.join("crates").join("bar").join("src").join("lib.rs"),
        wt.join("top.txt"),
    ] {
        assert!(
            check_write(&policy, &denied).is_err(),
            "{} must stay read-only",
            denied.display()
        );
    }
}

/// Write git's back pointer from the worktree gitdir to its `.git` file.
fn write_worktree_back_pointer(worktree_gitdir: &Path, wt: &Path) {
    std::fs::write(
        worktree_gitdir.join("gitdir"),
        format!("{}\n", wt.join(".git").display()),
    )
    .unwrap();
}

/// Make `common` look like a git directory: `HEAD`, `objects`, `refs`.
fn make_git_common(common: &Path) {
    std::fs::create_dir_all(common.join("objects")).unwrap();
    std::fs::create_dir_all(common.join("refs")).unwrap();
    std::fs::write(common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
}

#[test]
fn git_metadata_roots_resolves_relative_gitdir_against_worktree_root() {
    let dir = tempfile::tempdir().unwrap();
    let repo_git = dir.path().join("repo").join(".git");
    make_git_common(&repo_git);
    let worktree_gitdir = repo_git.join("worktrees").join("wt");
    std::fs::create_dir_all(&worktree_gitdir).unwrap();
    std::fs::write(worktree_gitdir.join("commondir"), "../..\n").unwrap();

    let wt = dir.path().join("wt");
    let scoped = wt.join("crates").join("foo");
    std::fs::create_dir_all(&scoped).unwrap();
    // Relative to `wt`, NOT to `wt/crates/foo`.
    std::fs::write(wt.join(".git"), "gitdir: ../repo/.git/worktrees/wt\n").unwrap();
    write_worktree_back_pointer(&worktree_gitdir, &wt);

    let expected = vec![
        canonicalize_nearest(&repo_git),
        canonicalize_nearest(&worktree_gitdir),
    ];
    assert_eq!(git_metadata_roots(&scoped), expected);
    assert_eq!(
        git_metadata_roots(&scoped.join("not_created_yet")),
        expected
    );
    // Git 2.48's relative back pointer resolves against the gitdir.
    std::fs::write(worktree_gitdir.join("gitdir"), "../../../../wt/.git\n").unwrap();
    assert_eq!(git_metadata_roots(&scoped), expected);
}

#[test]
fn a_gitdir_pointer_starting_with_a_tilde_is_not_resolved_under_home() {
    let home = home_dir().expect("the test sandbox set $HOME");
    let home_gitdir = home.join("x");
    std::fs::create_dir_all(&home_gitdir).unwrap();
    std::fs::write(home_gitdir.join("commondir"), ".\n").unwrap();

    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::write(wt.join(".git"), "gitdir: ~/x\n").unwrap();

    let roots = git_metadata_roots(&wt);
    let home = canonicalize_nearest(&home);
    assert!(!roots.iter().any(|r| r.starts_with(&home)), "{roots:?}");
    assert!(roots.is_empty(), "{roots:?}");
}

#[test]
fn git_metadata_roots_stops_at_nested_normal_checkout_inside_worktree() {
    let dir = tempfile::tempdir().unwrap();
    let repo_git = dir.path().join("repo").join(".git");
    make_git_common(&repo_git);
    let worktree_gitdir = repo_git.join("worktrees").join("wt");
    std::fs::create_dir_all(&worktree_gitdir).unwrap();
    std::fs::write(worktree_gitdir.join("commondir"), "../..\n").unwrap();

    let wt = dir.path().join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::write(wt.join(".git"), "gitdir: ../repo/.git/worktrees/wt\n").unwrap();
    write_worktree_back_pointer(&worktree_gitdir, &wt);
    // Sanity check: the outer worktree and plain subdirectories resolve.
    let plain_sub = wt.join("plain_sub");
    std::fs::create_dir_all(&plain_sub).unwrap();
    assert_eq!(git_metadata_roots(&wt).len(), 2);
    assert_eq!(git_metadata_roots(&plain_sub).len(), 2);

    // A normal checkout nested inside the linked worktree stops the walk.
    let nested = wt.join("vendor").join("nested");
    let nested_sub = nested.join("src");
    std::fs::create_dir_all(nested.join(".git")).unwrap();
    std::fs::create_dir_all(&nested_sub).unwrap();

    assert!(git_metadata_roots(&nested).is_empty());
    assert!(git_metadata_roots(&nested_sub).is_empty());
    assert_eq!(
        enclosing_git_dir(&nested_sub),
        Some(canonicalize_nearest(&nested.join(".git")))
    );
}

#[test]
fn git_metadata_roots_stops_at_malformed_dot_git_file_inside_worktree() {
    let dir = tempfile::tempdir().unwrap();
    let repo_git = dir.path().join("repo").join(".git");
    make_git_common(&repo_git);
    let worktree_gitdir = repo_git.join("worktrees").join("wt");
    std::fs::create_dir_all(&worktree_gitdir).unwrap();
    std::fs::write(worktree_gitdir.join("commondir"), "../..\n").unwrap();

    let wt = dir.path().join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::write(wt.join(".git"), "gitdir: ../repo/.git/worktrees/wt\n").unwrap();
    write_worktree_back_pointer(&worktree_gitdir, &wt);
    // Sanity check: the outer worktree and plain subdirectories resolve.
    let plain_sub = wt.join("plain_sub");
    std::fs::create_dir_all(&plain_sub).unwrap();
    assert_eq!(git_metadata_roots(&wt).len(), 2);
    assert_eq!(git_metadata_roots(&plain_sub).len(), 2);

    // 1. Unparseable `.git` file stops the walk.
    let garbage = wt.join("garbage");
    let garbage_sub = garbage.join("deep").join("sub");
    std::fs::create_dir_all(&garbage_sub).unwrap();
    std::fs::write(garbage.join(".git"), "not a gitdir pointer\n").unwrap();
    assert!(git_metadata_roots(&garbage).is_empty());
    assert!(git_metadata_roots(&garbage_sub).is_empty());

    // 2. `.git` file pointing at a non-existent gitdir stops the walk.
    let dangling = wt.join("dangling");
    let dangling_sub = dangling.join("sub");
    std::fs::create_dir_all(&dangling_sub).unwrap();
    std::fs::write(dangling.join(".git"), "gitdir: ../does-not-exist\n").unwrap();
    assert!(git_metadata_roots(&dangling_sub).is_empty());

    // 3. Valid gitdir with no `commondir` (e.g. a submodule) stops the walk.
    let submod_gitdir = repo_git.join("modules").join("submod");
    std::fs::create_dir_all(&submod_gitdir).unwrap();
    let submod = wt.join("submod");
    let submod_sub = submod.join("sub");
    std::fs::create_dir_all(&submod_sub).unwrap();
    std::fs::write(
        submod.join(".git"),
        format!("gitdir: {}\n", submod_gitdir.display()),
    )
    .unwrap();
    assert!(git_metadata_roots(&submod_sub).is_empty());

    // 4. Valid gitdir with a blank `commondir` stops the walk.
    let empty_common_gitdir = repo_git.join("worktrees").join("empty_common");
    std::fs::create_dir_all(&empty_common_gitdir).unwrap();
    std::fs::write(empty_common_gitdir.join("commondir"), "   \n").unwrap();
    let empty_common = wt.join("empty_common");
    let empty_common_sub = empty_common.join("sub");
    std::fs::create_dir_all(&empty_common_sub).unwrap();
    std::fs::write(
        empty_common.join(".git"),
        format!("gitdir: {}\n", empty_common_gitdir.display()),
    )
    .unwrap();
    assert!(git_metadata_roots(&empty_common_sub).is_empty());
}

#[test]
fn enclosing_git_dir_stops_at_nested_repo_or_worktree_root_inside_outer_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let outer = dir.path().join("outer");
    let plain_sub = outer.join("plain_sub");
    std::fs::create_dir_all(outer.join(".git")).unwrap();
    std::fs::create_dir_all(&plain_sub).unwrap();
    // Sanity check: a plain subdirectory inside `outer` gets `outer/.git`.
    assert_eq!(
        enclosing_git_dir(&plain_sub),
        Some(canonicalize_nearest(&outer.join(".git")))
    );

    // A nested normal repo root inside `outer` already owns its own `.git`
    // under cwd; `enclosing_git_dir` must NOT climb past it to `outer/.git`.
    let nested = outer.join("nested");
    let nested_sub = nested.join("src");
    std::fs::create_dir_all(nested.join(".git")).unwrap();
    std::fs::create_dir_all(&nested_sub).unwrap();
    assert_eq!(enclosing_git_dir(&nested), None);
    assert_eq!(
        enclosing_git_dir(&nested_sub),
        Some(canonicalize_nearest(&nested.join(".git")))
    );

    // A linked worktree root nested inside `outer` has a `.git` file;
    // `enclosing_git_dir` must stop there rather than granting `outer/.git`.
    let repo_git = dir.path().join("repo").join(".git");
    make_git_common(&repo_git);
    let wt_gitdir = repo_git.join("worktrees").join("wt");
    std::fs::create_dir_all(&wt_gitdir).unwrap();
    std::fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
    let wt = outer.join("wt");
    let wt_sub = wt.join("src");
    std::fs::create_dir_all(&wt_sub).unwrap();
    std::fs::write(
        wt.join(".git"),
        format!("gitdir: {}\n", wt_gitdir.display()),
    )
    .unwrap();
    write_worktree_back_pointer(&wt_gitdir, &wt);
    assert_eq!(enclosing_git_dir(&wt), None);
    assert_eq!(enclosing_git_dir(&wt_sub), None);
    let expected = vec![
        canonicalize_nearest(&repo_git),
        canonicalize_nearest(&wt_gitdir),
    ];
    assert_eq!(git_metadata_roots(&wt), expected);
    assert_eq!(git_metadata_roots(&wt_sub), expected);
}

/// A `.git` pointer adds only a real worktree layout and matching back pointer.
#[test]
fn git_metadata_roots_refuses_a_pointer_that_does_not_point_back() {
    let dir = tempfile::tempdir().unwrap();
    // A bare repository is the common directory itself, with no `.git` parent.
    let repo_git = dir.path().join("bare.git");
    let worktree_gitdir = repo_git.join("worktrees").join("wt");
    std::fs::create_dir_all(&worktree_gitdir).unwrap();
    std::fs::write(worktree_gitdir.join("commondir"), "../..\n").unwrap();
    let wt = dir.path().join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::write(wt.join(".git"), "gitdir: ../bare.git/worktrees/wt\n").unwrap();

    assert!(
        git_metadata_roots(&wt).is_empty(),
        "a worktree gitdir with no back pointer must add no root"
    );
    write_worktree_back_pointer(&worktree_gitdir, &wt);
    assert!(
        git_metadata_roots(&wt).is_empty(),
        "a common directory that is not a git directory must add no root"
    );
    make_git_common(&repo_git);
    assert_eq!(git_metadata_roots(&wt).len(), 2);

    // A back pointer naming another repository's `.git` is refused.
    std::fs::write(
        worktree_gitdir.join("gitdir"),
        format!("{}\n", dir.path().join("elsewhere").join(".git").display()),
    )
    .unwrap();
    assert!(
        git_metadata_roots(&wt).is_empty(),
        "a wrong back pointer must add no root"
    );
}

/// A crafted `.git` pointer (`commondir` at private data, nested worktrees fake) adds no root.
#[test]
fn git_metadata_roots_refuses_a_forged_pointer() {
    let dir = tempfile::tempdir().unwrap();
    let private = canonicalize_nearest(
        &hjkl_xdg::data_dir("hrdr").expect("the test sandbox sets a data dir"),
    );
    std::fs::create_dir_all(&private).unwrap();
    let fake = dir.path().join("fake");
    std::fs::create_dir_all(&fake).unwrap();
    std::fs::write(fake.join("commondir"), format!("{}\n", private.display())).unwrap();
    let sub = dir.path().join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join(".git"), "gitdir: ../fake\n").unwrap();
    assert!(
        git_metadata_roots(&sub).is_empty(),
        "forged commondir added a root"
    );

    let dev = dir.path().join("dev");
    make_git_common(&dev);
    let workspace = dev.join("worktrees").join("proj");
    let fake = workspace.join("fake");
    std::fs::create_dir_all(&fake).unwrap();
    std::fs::write(fake.join("commondir"), "../../..\n").unwrap();
    let sub = workspace.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join(".git"), "gitdir: ../fake\n").unwrap();
    std::fs::write(
        fake.join("gitdir"),
        format!("{}\n", sub.join(".git").display()),
    )
    .unwrap();
    assert!(
        git_metadata_roots(&sub).is_empty(),
        "nested worktrees gitdir added a root"
    );
}

/// A moved worktree's stale back pointer is refused with a conditional notice
/// naming the repository and `git worktree repair`.
#[test]
fn a_moved_worktree_notice_names_git_worktree_repair() {
    if !have_git() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (repo, wt) = repo_with_linked_worktree(dir.path());
    let moved = dir.path().join("wt-moved");
    std::fs::rename(&wt, &moved).unwrap();
    assert!(
        git_metadata_roots(&moved).is_empty(),
        "stale pointer added a root"
    );

    let policy = SandboxPolicy::for_agent(SandboxMode::Write, &moved, &[]);
    let mine = notices();
    let _cmd = shell_command_with_backend(
        OsSandboxBackend::None,
        crate::Shell::Bash,
        "true",
        &policy,
        &mine,
        true,
    );
    let all: Vec<_> = std::iter::from_fn(|| mine.take()).collect();
    let common = canonicalize_nearest(&repo.join(".git"));
    assert!(
        all.iter().any(|n| n.contains("git worktree repair")
            && n.contains(&common.display().to_string())
            && n.contains("if you moved this worktree")),
        "{all:?}"
    );
}

#[cfg(unix)]
#[test]
fn a_dot_git_symlink_leading_out_of_its_repository_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let repo = dir.path().join("repo");
    let sub = repo.join("src");
    std::fs::create_dir_all(&sub).unwrap();
    std::os::unix::fs::symlink(&outside, repo.join(".git")).unwrap();
    assert_eq!(enclosing_git_dir(&sub), None);
    assert_eq!(enclosing_git_dir(&repo), None);
    assert!(git_metadata_roots(&sub).is_empty());

    let outside_file = dir.path().join("outside.gitdir");
    std::fs::write(&outside_file, "gitdir: nowhere\n").unwrap();
    let repo2 = dir.path().join("repo2");
    let sub2 = repo2.join("src");
    std::fs::create_dir_all(&sub2).unwrap();
    std::os::unix::fs::symlink(&outside_file, repo2.join(".git")).unwrap();
    assert_eq!(enclosing_git_dir(&sub2), None);
    assert!(git_metadata_roots(&sub2).is_empty());
}

/// A git root inside hrdr's private directories is dropped.
#[test]
fn a_git_root_inside_hrdr_private_dirs_is_dropped() {
    let data = canonicalize_nearest(
        &hjkl_xdg::data_dir("hrdr").expect("the test sandbox sets a data dir"),
    );
    let repo = data.join("sessions").join("repo");
    std::fs::create_dir_all(repo.join(".git").join("refs")).unwrap();
    let scoped = repo.join("crate");
    std::fs::create_dir_all(&scoped).unwrap();
    let policy = SandboxPolicy::for_agent(SandboxMode::Write, &scoped, &[]);
    assert!(
        !policy
            .writable_roots
            .contains(&canonicalize_nearest(&repo.join(".git"))),
        "a git root inside hrdr's data directory must be dropped"
    );
    assert!(
        check_write(&policy, &repo.join(".git").join("index")).is_err(),
        "a gitdir inside hrdr's data directory must not be writable"
    );
}

#[cfg(unix)]
#[test]
fn dangling_dot_git_symlink_stops_both_git_root_resolvers() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Inside a normal checkout: a dangling `.git` symlink stops
    //    `enclosing_git_dir` from climbing to the outer `.git/`.
    let outer = dir.path().join("outer");
    let outer_plain = outer.join("plain_sub");
    std::fs::create_dir_all(outer.join(".git")).unwrap();
    std::fs::create_dir_all(&outer_plain).unwrap();
    assert_eq!(
        enclosing_git_dir(&outer_plain),
        Some(canonicalize_nearest(&outer.join(".git")))
    );

    let broken_in_outer = outer.join("broken");
    let broken_in_outer_sub = broken_in_outer.join("sub");
    std::fs::create_dir_all(&broken_in_outer_sub).unwrap();
    std::os::unix::fs::symlink(
        dir.path().join("no-such-target"),
        broken_in_outer.join(".git"),
    )
    .unwrap();
    assert_eq!(enclosing_git_dir(&broken_in_outer), None);
    assert_eq!(enclosing_git_dir(&broken_in_outer_sub), None);

    // 2. Inside a linked worktree: a dangling `.git` symlink stops
    //    `git_metadata_roots` from climbing to the outer worktree's `.git`.
    let repo_git = dir.path().join("repo").join(".git");
    make_git_common(&repo_git);
    let wt_gitdir = repo_git.join("worktrees").join("wt");
    std::fs::create_dir_all(&wt_gitdir).unwrap();
    std::fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
    let wt = dir.path().join("wt");
    let wt_plain = wt.join("plain_sub");
    std::fs::create_dir_all(&wt_plain).unwrap();
    std::fs::write(wt.join(".git"), "gitdir: ../repo/.git/worktrees/wt\n").unwrap();
    write_worktree_back_pointer(&wt_gitdir, &wt);
    assert_eq!(git_metadata_roots(&wt_plain).len(), 2);

    let broken_in_wt = wt.join("broken");
    let broken_in_wt_sub = broken_in_wt.join("sub");
    std::fs::create_dir_all(&broken_in_wt_sub).unwrap();
    std::os::unix::fs::symlink(dir.path().join("no-such-target"), broken_in_wt.join(".git"))
        .unwrap();
    assert!(git_metadata_roots(&broken_in_wt).is_empty());
    assert!(git_metadata_roots(&broken_in_wt_sub).is_empty());
}

/// "Is it under a writable root" is the ONLY question a write has to answer.
///
/// There used to be a second one: a `.git` component anywhere in the
/// canonical path was refused to the file tools, on the theory that
/// `.git/hooks/pre-commit` is a file the user's next commit executes. It is
/// deleted, and this pins the deletion — `shell` reached every one of those
/// paths regardless (`git config`, a heredoc, `printf >`), so the guard
/// stopped the honest path and nothing else, while refusing legitimate
/// `.git/info/exclude` edits and the hooks a user had asked for. Oversight of
/// git belongs at the shell layer, where guardrails run.
#[test]
fn a_writable_root_is_writable_all_the_way_down() {
    let dir = tempfile::tempdir().unwrap();
    let root = canonicalize_nearest(dir.path());
    // Struct literal, not `for_agent`: the subject is paths *inside* the
    // root, and a writable `env::temp_dir()` root only adds noise.
    let policy = SandboxPolicy {
        mode: SandboxMode::Write,
        writable_roots: vec![root.clone()],
        readable_roots: vec![root],
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    };

    for allowed in [
        ".git/hooks/pre-commit",
        ".git/config",
        ".git/info/exclude",
        "vendor/dep/.git/hooks/post-checkout",
        ".hrdr/commands/helpful.md",
        ".claude/agents/reviewer.md",
        "src/main.rs",
        ".gitignore",
        ".github/ci.yml",
    ] {
        check_write(&policy, &dir.path().join(allowed))
            .unwrap_or_else(|e| panic!("{allowed} must be writable: {e}"));
    }

    // Outside the root is still refused — removing the metadata rule did not
    // remove the boundary.
    let outside = dir.path().parent().unwrap().join("hrdr-outside-probe");
    check_write(&policy, &outside).unwrap_err();

    // …including through a symlink, which is why the check is on canonical
    // paths rather than on the string the model typed.
    let link = dir.path().join("escape");
    if hrdr_test_support::symlink_or_skip(dir.path().parent().unwrap(), &link) {
        check_write(&policy, &link.join("hrdr-outside-probe")).unwrap_err();
    }
}

/// hrdr can itself be launched inside a linked worktree (the user made one,
/// or another harness did), where `<cwd>/.git` is a *file* pointing at the
/// parent repo and a commit writes objects and refs that live outside the
/// worktree entirely. The paths a real commit on the worktree's branch
/// writes in the parent's `.git` must be under the policy's roots — the set
/// the OS confinement is built from — or that commit fails from a confined
/// shell.
#[test]
fn a_linked_worktree_commit_writes_only_inside_the_roots() {
    if !have_git() {
        return; // best-effort: exercise the real backend when available
    }
    let dir = tempfile::tempdir().unwrap();
    let (repo, wt) = repo_with_linked_worktree(dir.path());
    // The write-mode shape from `for_agent`, minus the temp/scratch roots
    // that would cover the whole test tree.
    let mut roots = vec![wt.clone()];
    roots.extend(git_metadata_roots(&wt));
    let policy = SandboxPolicy {
        mode: SandboxMode::Write,
        writable_roots: canonical_roots(roots),
        readable_roots: Vec::new(),
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    };

    std::fs::write(wt.join("f.txt"), "hi").unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&wt)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&["add", "f.txt"]);
    git(&[
        "-c",
        "user.email=t@example.com",
        "-c",
        "user.name=t",
        "commit",
        "-q",
        "-m",
        "mine",
    ]);
    let commit = git(&["rev-parse", "HEAD"]);
    let common = canonicalize_nearest(&repo.join(".git"));
    let (fan, rest) = commit.split_at(2);
    for written in [
        common.join("refs").join("heads").join("feature"),
        // The lock git renames over the ref.
        common.join("refs").join("heads").join("feature.lock"),
        common
            .join("logs")
            .join("refs")
            .join("heads")
            .join("feature"),
        common.join("objects").join(fan).join(rest),
        common.join("worktrees").join("wt").join("index"),
        common
            .join("worktrees")
            .join("wt")
            .join("logs")
            .join("HEAD"),
    ] {
        // `check_write` is lexical, so a path git never wrote would pass
        // too: hold the list to the commit. The lock is gone once renamed.
        let lock = written.extension().is_some_and(|ext| ext == "lock");
        assert!(
            lock || written.exists(),
            "the commit wrote no {}",
            written.display()
        );
        check_write(&policy, &written)
            .unwrap_or_else(|e| panic!("{} must be writable: {e}", written.display()));
    }
}

#[test]
fn seatbelt_profile_lists_every_writable_root() {
    let policy = SandboxPolicy {
        mode: SandboxMode::Write,
        writable_roots: vec![PathBuf::from("/work/wt"), PathBuf::from("/tmp/scratch")],
        readable_roots: Vec::new(),
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    };
    assert_eq!(
        seatbelt_profile(SandboxMode::Write, &policy),
        concat!(
            "(version 1)\n",
            "(deny default)\n",
            "(allow process-fork)\n",
            "(allow process-exec*)\n",
            "(allow signal)\n",
            "(allow sysctl-read)\n",
            "(allow mach-lookup)\n",
            "(allow ipc-posix*)\n",
            "(allow file-read*)\n",
            "(allow file-write* (subpath \"/dev/null\") (subpath \"/dev/zero\") (subpath \"/dev/random\") (subpath \"/dev/urandom\"))\n",
            "(allow file-write* (subpath \"/work/wt\") (subpath \"/tmp/scratch\"))\n",
            "(allow network*)\n",
        )
    );

    // A `/private/…` root also grants its public spelling — defensive, not
    // the fix for the watch tool's macOS test (that was the `/dev/null`
    // write above; the check died on `2>/dev/null` before the roots line
    // was ever reached). Roots without the prefix gain nothing (the
    // whole-profile assertion above pins that), and a root that is already
    // the public spelling is not duplicated.
    let mac = SandboxPolicy {
        mode: SandboxMode::Write,
        writable_roots: vec![
            PathBuf::from("/private/var/folders/ab/T"),
            PathBuf::from("/Users/me/work"),
        ],
        readable_roots: Vec::new(),
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    };
    let profile = seatbelt_profile(SandboxMode::Write, &mac);
    assert!(
        profile.contains(
            "(allow file-write* (subpath \"/private/var/folders/ab/T\") \
                 (subpath \"/Users/me/work\") (subpath \"/var/folders/ab/T\"))"
        ),
        "{profile}"
    );
    let literal = SandboxPolicy {
        mode: SandboxMode::Write,
        writable_roots: vec![PathBuf::from("/var/folders/ab/T")],
        readable_roots: Vec::new(),
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    };
    assert_eq!(
        seatbelt_profile(SandboxMode::Write, &literal)
            .matches("(subpath \"/var/folders/ab/T\")")
            .count(),
        1,
        "a root already in its public spelling is granted once, not re-derived"
    );

    // A quote in a path is escaped, not left to break the profile.
    let odd = SandboxPolicy {
        mode: SandboxMode::Write,
        writable_roots: vec![PathBuf::from("/work/we\"ird")],
        readable_roots: Vec::new(),
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    };
    assert!(
        seatbelt_profile(SandboxMode::Write, &odd)
            .contains("(allow file-write* (subpath \"/work/we\\\"ird\"))"),
        "{}",
        seatbelt_profile(SandboxMode::Write, &odd)
    );

    // With no writable roots the write line is absent entirely: an
    // unfiltered `(allow file-write*)` would allow every write there is.
    let empty = SandboxPolicy {
        mode: SandboxMode::Write,
        writable_roots: Vec::new(),
        readable_roots: Vec::new(),
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    };
    assert_eq!(
        seatbelt_profile(SandboxMode::Write, &empty)
            .matches("(allow file-write*")
            .count(),
        1,
        "an empty root set must not open project writes — only the device line stays"
    );
}

/// The argv as strings, for readable assertions.
fn argv(args: &[std::ffi::OsString]) -> Vec<String> {
    args.iter().map(|a| a.to_string_lossy().into()).collect()
}

/// Every profile says `(allow network*)`, in every mode — the sandbox confines
/// the filesystem and nothing else.
///
/// Asserted as the WHOLE profile rather than as a substring, because what has
/// to be true is that nothing else moved: SBPL is last-match-wins, so a stray
/// later `deny` would undo an earlier `allow` silently and a `contains` check
/// would never see it.
#[test]
fn every_seatbelt_profile_allows_the_network() {
    let policy = SandboxPolicy {
        mode: SandboxMode::Write,
        writable_roots: vec![PathBuf::from("/work/wt")],
        readable_roots: Vec::new(),
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    };
    assert_eq!(
        seatbelt_profile(SandboxMode::Write, &policy),
        concat!(
            "(version 1)\n",
            "(deny default)\n",
            "(allow process-fork)\n",
            "(allow process-exec*)\n",
            "(allow signal)\n",
            "(allow sysctl-read)\n",
            "(allow mach-lookup)\n",
            "(allow ipc-posix*)\n",
            "(allow file-read*)\n",
            "(allow file-write* (subpath \"/dev/null\") (subpath \"/dev/zero\") (subpath \"/dev/random\") (subpath \"/dev/urandom\"))\n",
            "(allow file-write* (subpath \"/work/wt\"))\n",
            "(allow network*)\n",
        )
    );
    for mode in [SandboxMode::Read, SandboxMode::Jail] {
        assert!(
            seatbelt_profile(mode, &policy).contains("(allow network*)"),
            "{mode} must not confine the network"
        );
    }
}

/// Read mode with a private cache root: broad reads, device writes plus the
/// canonical and literal-sibling spellings of that one root, and nothing else
/// (`(deny default)` refuses every other write).
#[test]
fn seatbelt_read_profile_allows_only_the_private_cache_root() {
    let root = PathBuf::from("/private/var/folders/ab/cd/T/hrdr-scratch-1-a/read");
    let policy = SandboxPolicy {
        mode: SandboxMode::Read,
        writable_roots: vec![root.clone()],
        readable_roots: vec![PathBuf::from("/work/wt")],
        cache_roots: vec![root],
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    };
    assert_eq!(
        seatbelt_profile(SandboxMode::Read, &policy),
        concat!(
            "(version 1)\n",
            "(deny default)\n",
            "(allow process-fork)\n",
            "(allow process-exec*)\n",
            "(allow signal)\n",
            "(allow sysctl-read)\n",
            "(allow mach-lookup)\n",
            "(allow ipc-posix*)\n",
            "(allow file-read*)\n",
            "(allow file-write* (subpath \"/dev/null\") (subpath \"/dev/zero\") (subpath \"/dev/random\") (subpath \"/dev/urandom\"))\n",
            "(allow file-write* (subpath \"/private/var/folders/ab/cd/T/hrdr-scratch-1-a/read\") (subpath \"/var/folders/ab/cd/T/hrdr-scratch-1-a/read\"))\n",
            "(allow network*)\n",
        )
    );
}

/// Jail grants no writes at all and narrows reads to the system directories
/// plus the readable roots.
#[test]
fn seatbelt_strict_profile_allows_no_writes_and_only_the_read_roots() {
    let policy = SandboxPolicy {
        mode: SandboxMode::Jail,
        writable_roots: Vec::new(),
        readable_roots: vec![PathBuf::from("/work/wt")],
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    };
    assert_eq!(
        seatbelt_profile(SandboxMode::Jail, &policy),
        concat!(
            "(version 1)\n",
            "(deny default)\n",
            "(allow process-fork)\n",
            "(allow process-exec*)\n",
            "(allow signal)\n",
            "(allow sysctl-read)\n",
            "(allow mach-lookup)\n",
            "(allow ipc-posix*)\n",
            "(allow file-read* (subpath \"/usr\") (subpath \"/bin\") (subpath \"/sbin\")\n",
            "  (subpath \"/System\") (subpath \"/Library\") (subpath \"/private/etc\")\n",
            "  (subpath \"/dev\") (subpath \"/work/wt\"))\n",
            "(allow network*)\n",
        )
    );
}

/// The Seatbelt argv: `-p <profile> -- <shell> -c <cmd>`, and the wrapper
/// is the pinned absolute path, never a `PATH` lookup.
#[test]
fn seatbelt_args_pass_the_profile_then_the_shell_invocation() {
    assert_eq!(SEATBELT_PROGRAM, "/usr/bin/sandbox-exec");
    let policy = SandboxPolicy {
        mode: SandboxMode::Write,
        writable_roots: vec![PathBuf::from("/work/wt")],
        readable_roots: Vec::new(),
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    };
    let args = argv(&seatbelt_args(&policy, crate::Shell::Bash, "echo hi"));
    assert_eq!(args[0], "-p");
    assert_eq!(args[1], seatbelt_profile(SandboxMode::Write, &policy));
    assert_eq!(args[2..], ["--", "bash", "-c", "echo hi"]);
}

/// CI must exercise a REAL backend, not the `None` fallback. Without this,
/// every backend test on the runner could be silently confining nothing and
/// still pass: `detect_backend` degrades to `None` by design, which is right
/// for a user's machine and wrong for the job that is supposed to prove the
/// backend works.
///
/// macOS always ships `/usr/bin/sandbox-exec`, so `Seatbelt` is not a guess.
/// Linux is deliberately not asserted here — Landlock needs the LSM enabled
/// in `/sys/kernel/security/lsm`, which is a property of the runner image
/// rather than of this code.
#[test]
fn ci_runs_a_real_os_backend() {
    if std::env::var_os("CI").is_none() {
        return;
    }
    if cfg!(windows) {
        assert_eq!(
            detect_backend(),
            OsSandboxBackend::LowIntegrity,
            "every supported Windows has Mandatory Integrity Control, so a CI \
                 run that detects no backend means `current_exe` failed and the \
                 Low-integrity assertions below it are vacuous"
        );
    }
    if cfg!(target_os = "macos") {
        assert_eq!(
            detect_backend(),
            OsSandboxBackend::Seatbelt,
            "macOS ships /usr/bin/sandbox-exec, so a CI run that detects no \
                 backend is a broken environment and every Seatbelt assertion \
                 below it is vacuous"
        );
    }
}

/// The wrapper argv, checked on every platform so the shape cannot rot
/// where it is not built: `__sandbox-exec -- <shell> <invocation args>`,
/// mirroring Seatbelt's `-p <profile> -- <shell> -c <cmd>`. The shell is
/// the resolved executable, not the bare name: the wrapper's own spawn
/// would otherwise search System32 first and find WSL's `bash` on Windows.
#[test]
fn low_integrity_args_wrap_the_shell_invocation() {
    let shell = crate::Shell::Bash;
    let invocation = shell.invocation("echo hi");
    let args = argv(&low_integrity_args(shell, &invocation, true));
    assert_eq!(args[0], SANDBOX_EXEC_ARG);
    assert_eq!(args[1..4], ["--unix-style-paths", "true", "--"]);
    assert_eq!(args[4], shell.executable().to_string_lossy());
    let shell_argv = if cfg!(windows) {
        ["-c", "eval ${HRDR_SHELL_SCRIPT:-exit 125}"]
    } else {
        ["-c", "echo hi"]
    };
    assert_eq!(args[5..], shell_argv);
}

#[test]
fn low_integrity_args_pass_the_shell_invocation_on_unchanged_for_both_styles() {
    let command = r#"-- C:\raw\path "quoted value" \\server\share"#;
    for style in [true, false] {
        let shell = crate::Shell::Bash;
        let args = low_integrity_args(shell, &shell.invocation(command), style);
        assert_eq!(args[1], "--unix-style-paths");
        assert_eq!(args[2], style.to_string().as_str());
        assert_eq!(args[3], "--");
        let raw = shell.command(command);
        let raw = raw.as_std();
        assert_eq!(args[4], raw.get_program());
        assert_eq!(args[5..], raw.get_args().collect::<Vec<_>>());
        // On Windows the command itself is not in that argv at all: it
        // rides in the environment the wrapper's shell inherits.
        let carries_command = raw.get_envs().any(|(key, value)| {
            key == crate::tools::shell::SHELL_COMMAND_VAR
                && value == Some(std::ffi::OsStr::new(command))
        });
        assert_eq!(carries_command, cfg!(windows));
    }
}

#[cfg(windows)]
#[test]
fn read_backend_forwards_path_style_without_changing_shell_argv() {
    let dir = tempfile::tempdir().unwrap();
    let policy = SandboxPolicy::for_agent(SandboxMode::Read, dir.path(), &[]);
    let root = policy
        .cache_roots
        .first()
        .expect("read policy carries its LocalLow cache root");
    for style in [true, false] {
        let shell = crate::Shell::Bash;
        let command = r"-- C:\raw\path";
        let cmd = shell_command_with_backend(
            OsSandboxBackend::LowIntegrity,
            shell,
            command,
            &policy,
            &notices(),
            style,
        );
        assert_eq!(cmd.as_std().get_program(), std::env::current_exe().unwrap());
        assert_eq!(
            cmd.as_std().get_args().collect::<Vec<_>>(),
            low_integrity_args(shell, &shell.invocation(command), style)
        );
        // The command itself travels in the environment, which the shell
        // inherits from the wrapper. Besides the Read cache/temp overrides,
        // the environment matches an unconfined spawn's.
        let overrides = ["npm_config_cache", "TMPDIR", "TMP", "TEMP"];
        let unconfined = shell.command(command);
        let rest = |cmd: &tokio::process::Command| {
            cmd.as_std()
                .get_envs()
                .filter(|(key, _)| {
                    !overrides
                        .iter()
                        .any(|name| key.eq_ignore_ascii_case(std::ffi::OsStr::new(name)))
                })
                .map(|(k, v)| (k.to_os_string(), v.map(ToOwned::to_owned)))
                .collect::<Vec<_>>()
        };
        assert_eq!(rest(&cmd), rest(&unconfined));
        for (key, expected) in [
            ("npm_config_cache", root.join("npm-cache")),
            ("TMPDIR", root.join("tmp")),
            ("TMP", root.join("tmp")),
            ("TEMP", root.join("tmp")),
        ] {
            assert_eq!(
                cmd_env(&cmd, key),
                Some(expected.clone().into_os_string()),
                "{key} must point inside the Read cache root"
            );
        }
        assert!(
            cmd.as_std()
                .get_envs()
                .any(|(key, value)| key == crate::tools::shell::SHELL_COMMAND_VAR
                    && value == Some(std::ffi::OsStr::new(command))),
            "the wrapper carries the command"
        );
    }

    // Write and None never get `npm_config_cache` set on them, and Write with
    // an ordinary (non-dropped) temp root keeps its inherited temp vars.
    for mode in [SandboxMode::Write, SandboxMode::None] {
        let other = SandboxPolicy::for_agent(mode, dir.path(), &[]);
        let cmd = shell_command_with_backend(
            OsSandboxBackend::LowIntegrity,
            crate::Shell::Bash,
            "echo hi",
            &other,
            &notices(),
            true,
        );
        assert_eq!(cmd_env(&cmd, "npm_config_cache"), None, "{mode:?}");
        assert_ne!(
            cmd_env(&cmd, "TMPDIR"),
            Some(root.join("tmp").into_os_string()),
            "{mode:?} must never borrow the Read mode's temp dir"
        );
    }
}

#[cfg(windows)]
#[test]
fn windows_read_scratch_root_lives_in_the_profile_locallow_hrdr_dir() {
    let profile = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .expect("the test sandbox set USERPROFILE");
    assert!(profile.is_absolute());
    let parent = super::scratch::windows_read_parent_from_profile(&profile);
    assert_eq!(
        parent,
        profile.join("AppData").join("LocalLow").join("hrdr"),
        "LocalLow, never Medium-labelled Local\\Temp"
    );
    let root = super::scratch::read_scratch_root(Path::new("ignored")).expect("LocalLow root");
    assert!(root.starts_with(&parent), "{root:?}");
    assert!(
        root.starts_with(&profile),
        "inside test-sandboxed USERPROFILE"
    );
    assert_eq!(
        super::scratch::read_scratch_root(Path::new("also-ignored")),
        Some(root.clone()),
        "cached across calls so set_cwd keeps the same root"
    );
    for sub in ["", "npm-cache", "tmp"] {
        assert!(root.join(sub).is_dir(), "{sub} created");
    }
    let jail = SandboxPolicy::for_agent(SandboxMode::Jail, &profile, &[]);
    assert!(jail.writable_roots.is_empty() && jail.cache_roots.is_empty());
}

/// A Low-integrity child can write nowhere the user owns outside Low-labelled
/// LocalLow (where `Read`'s private cache lives), so the backend is wired up
/// only for `Read` — the mode whose writable roots all sit there.
/// `Write` must keep falling through to the notice until its roots can be
/// labelled, or it would refuse every write it exists to permit.
#[cfg(windows)]
#[test]
fn windows_write_mode_is_not_confined_yet_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let policy = SandboxPolicy {
        mode: SandboxMode::Write,
        writable_roots: vec![canonicalize_nearest(dir.path())],
        readable_roots: Vec::new(),
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    };
    let n = notices();
    let _ = shell_command_with_backend(
        OsSandboxBackend::LowIntegrity,
        crate::Shell::Bash,
        "echo hi",
        &policy,
        &n,
        true,
    );
    assert_eq!(n.take().as_deref(), Some(NO_OS_SANDBOX_NOTICE));
}

// The end-to-end Windows test does NOT live here. The backend re-execs
// `std::env::current_exe()`, which in a `hrdr-tools` unit test is the TEST
// BINARY — this crate ships no hrdr binary to re-exec — so the spawn fed
// `__sandbox-exec -- …` to libtest as filter arguments and wedged the
// Windows job for 37 minutes. It is an integration test in
// `apps/hrdr/tests/sandbox_windows.rs`, where `CARGO_BIN_EXE_hrdr` names the
// real wrapper.

/// The real thing, on the only platform that has it: a write outside the
/// roots is refused by the kernel, a write inside lands.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn shell_write_outside_roots_is_denied_under_seatbelt() {
    if hrdr_test_support::skip_for_want_of(SEATBELT_PROGRAM, Path::new(SEATBELT_PROGRAM).exists()) {
        return;
    }
    let detected = crate::Shell::detect();
    if hrdr_test_support::skip_for_want_of("a shell (bash or sh)", detected.is_some()) {
        return;
    }
    let shell = detected.expect("checked above");
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    // Struct literal, not `for_agent`: a writable `env::temp_dir()` root
    // would cover the "outside" tempdir too (the slice-3/5/6 trap).
    let policy = SandboxPolicy {
        mode: SandboxMode::Write,
        writable_roots: vec![canonicalize_nearest(dir.path())],
        readable_roots: Vec::new(),
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    };

    let target = canonicalize_nearest(outside.path()).join("escaped");
    let mut cmd = shell_command_with_backend(
        OsSandboxBackend::Seatbelt,
        shell,
        &format!("echo x > {}", target.display()),
        &policy,
        &notices(),
        true,
    );
    cmd.current_dir(dir.path());
    let out = cmd.output().await.unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(!out.status.success(), "the write was allowed: {stderr}");
    assert!(stderr.contains("Operation not permitted"), "{stderr}");
    assert!(!target.exists(), "the write landed anyway");

    let inside = canonicalize_nearest(dir.path()).join("mine");
    let mut cmd = shell_command_with_backend(
        OsSandboxBackend::Seatbelt,
        shell,
        &format!("echo x > {}", inside.display()),
        &policy,
        &notices(),
        true,
    );
    cmd.current_dir(dir.path());
    let out = cmd.output().await.unwrap();
    assert!(
        out.status.success(),
        "the cwd write was blocked: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(std::fs::read_to_string(&inside).unwrap().trim(), "x");
}

/// The canonical skip guard for the end-to-end tests: this machine's real
/// backend when it has one, plus a shell to run through it.
#[cfg(target_os = "linux")]
fn confined_shell() -> Option<crate::Shell> {
    if detect_backend() == OsSandboxBackend::None {
        return None; // best-effort: exercise the real backend when available
    }
    crate::Shell::detect()
}

/// Run `command` through the real `shell` tool with `ctx`'s policy.
#[cfg(target_os = "linux")]
async fn run_shell(shell: crate::Shell, ctx: &crate::ToolContext, command: &str) -> String {
    use crate::Tool as _;
    crate::ShellTool::new(shell)
        .execute(
            serde_json::json!({"command": command, "timeout_secs": 60}),
            ctx,
        )
        .await
        .unwrap()
}

/// A write outside the roots dies in the kernel, not in the guard: the
/// mount is read-only, so the redirect fails and nothing is created. This
/// is the escape that motivated the whole feature, at the shell layer.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn shell_write_outside_roots_is_refused_by_the_kernel() {
    let Some(shell) = confined_shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    // A `for_agent` policy would bind `env::temp_dir()` writable and the
    // second tempdir with it; confine to the cwd alone.
    let ctx = confined_ctx(dir.path(), SandboxMode::Write);

    // The wording is the backend's, not ours: both EACCES (Landlock) and
    // EROFS (a read-only filesystem) are asserted because the *property* is
    // what matters — the write does not land.
    let refused =
        |out: &str| out.contains("Read-only file system") || out.contains("Permission denied");

    let target = outside.path().join("escaped");
    let out = run_shell(shell, &ctx, &format!("echo x > {}", target.display())).await;
    assert!(refused(&out), "{out}");
    assert!(!target.exists(), "the write landed anyway");

    // …including the shape actually observed in the wild: `cd` out first.
    let out = run_shell(
        shell,
        &ctx,
        &format!("cd {} && echo x > escaped2", outside.path().display()),
    )
    .await;
    assert!(refused(&out), "{out}");
    assert!(!outside.path().join("escaped2").exists());
}

/// The flip side: everything the default root set covers really is
/// writable inside the sandbox, or no build would survive it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn shell_write_in_cwd_and_tmp_succeeds_confined() {
    let Some(shell) = confined_shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = crate::ToolContext::new(dir.path().to_path_buf());
    ctx.sandbox = std::sync::Arc::new(SandboxPolicy::for_agent(
        SandboxMode::Write,
        dir.path(),
        &[],
    ));

    let in_cwd = dir.path().join("in-cwd");
    let in_scratch = session_scratch_dir().join("confined-write-probe");
    let out = run_shell(
        shell,
        &ctx,
        &format!(
            "echo a > {} && echo b > {}",
            in_cwd.display(),
            in_scratch.display()
        ),
    )
    .await;
    assert!(!out.contains("[exit status"), "{out}");
    assert_eq!(std::fs::read_to_string(&in_cwd).unwrap().trim(), "a");
    assert_eq!(std::fs::read_to_string(&in_scratch).unwrap().trim(), "b");
    let _ = std::fs::remove_file(&in_scratch);
}

/// hrdr launched inside a linked worktree commits there, from the
/// confined shell, while the parent checkout's files stay read-only:
/// [`git_metadata_roots`] grants the parent repo's git directory, never its
/// working tree.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_linked_worktree_commits_but_the_parent_checkout_stays_blocked() {
    let Some(shell) = confined_shell() else {
        return;
    };
    if !have_git() {
        return; // best-effort: exercise the real backend when available
    }
    let dir = tempfile::tempdir().unwrap();
    let (repo, wt) = repo_with_linked_worktree(dir.path());

    // Struct literal, not `for_agent`: the repo lives in a tempdir, and a
    // writable `env::temp_dir()` root would make the parent writable too
    // and void the whole test.
    let mut roots = vec![canonicalize_nearest(&wt)];
    roots.extend(
        git_metadata_roots(&wt)
            .iter()
            .map(|r| canonicalize_nearest(r)),
    );
    let mut ctx = crate::ToolContext::new(wt.clone());
    ctx.sandbox = std::sync::Arc::new(SandboxPolicy {
        mode: SandboxMode::Write,
        writable_roots: roots,
        readable_roots: Vec::new(),
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    });

    std::fs::write(wt.join("f.txt"), "hi").unwrap();
    let ident = "-c user.email=t@example.com -c user.name=t";
    let out = run_shell(
        shell,
        &ctx,
        &format!("git add f.txt && git {ident} commit -q -m mine"),
    )
    .await;
    assert!(
        !out.contains("[exit status"),
        "the worktree commit failed: {out}"
    );
    let log = std::process::Command::new("git")
        .args(["log", "--oneline"])
        .current_dir(&wt)
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&log.stdout).contains("mine"),
        "the commit did not land: {log:?}"
    );

    // The parent checkout's working tree is outside the roots.
    let escaped = repo.join("escaped.txt");
    let out = run_shell(shell, &ctx, &format!("printf x > '{}'", escaped.display())).await;
    assert!(
        out.contains("[exit status"),
        "the parent checkout was written: {out}"
    );
    assert!(!escaped.exists(), "a file landed in the parent checkout");
}

/// A confined shell rooted in a subdirectory of a linked worktree can
/// commit there while both the parent checkout and sibling directories in
/// the linked worktree stay read-only.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_linked_worktree_subdirectory_commits_while_parent_and_siblings_stay_blocked() {
    let Some(shell) = confined_shell() else {
        return;
    };
    if !have_git() {
        return; // best-effort: exercise the real backend when available
    }
    let dir = tempfile::tempdir().unwrap();
    let (repo, wt) = repo_with_linked_worktree(dir.path());
    let scoped = wt.join("crates").join("foo");
    let sibling = wt.join("crates").join("bar");
    std::fs::create_dir_all(&scoped).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();

    let mut roots = vec![canonicalize_nearest(&scoped)];
    roots.extend(
        git_metadata_roots(&scoped)
            .iter()
            .map(|r| canonicalize_nearest(r)),
    );
    let mut ctx = crate::ToolContext::new(scoped.clone());
    ctx.sandbox = std::sync::Arc::new(SandboxPolicy {
        mode: SandboxMode::Write,
        writable_roots: roots,
        readable_roots: Vec::new(),
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    });

    std::fs::write(scoped.join("f.txt"), "hi").unwrap();
    let ident = "-c user.email=t@example.com -c user.name=t";
    let out = run_shell(
        shell,
        &ctx,
        &format!("git add f.txt && git {ident} commit -q -m sub-mine"),
    )
    .await;
    assert!(
        !out.contains("[exit status"),
        "the worktree subdirectory commit failed: {out}"
    );
    let log = std::process::Command::new("git")
        .args(["log", "--oneline"])
        .current_dir(&scoped)
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&log.stdout).contains("sub-mine"),
        "the commit did not land: {log:?}"
    );

    for escaped in [repo.join("escaped.txt"), sibling.join("escaped.txt")] {
        let out = run_shell(shell, &ctx, &format!("printf x > '{}'", escaped.display())).await;
        assert!(
            out.contains("[exit status"),
            "{} was written: {out}",
            escaped.display()
        );
        assert!(!escaped.exists(), "a file landed at {}", escaped.display());
    }
}

/// **`jail`'s read confinement is in-process, and that is the whole of it.**
///
/// Read confinement in `jail` mode is entirely in-process via
/// [`SandboxPolicy::check_read`], applied on every tool call. There is no OS
/// mount to confine — and a jailed agent has no `shell` and no
/// LSP, so nothing it calls ever spawns a subprocess for an OS layer to
/// confine anyway. The in-process check works on every platform with no
/// backend at all.
#[test]
fn jails_read_confinement_is_the_in_process_guard() {
    let dir = tempfile::tempdir().unwrap();
    let policy = SandboxPolicy::for_agent(SandboxMode::Jail, dir.path(), &[]);

    let inside = dir.path().join("audit-me.rs");
    assert!(
        policy
            .check_read(&canonicalize_nearest(&inside), &inside, true)
            .is_ok(),
        "its own working directory is readable, or it cannot audit anything"
    );
    for outside in [Path::new("/etc/hostname"), Path::new("/usr/bin/env")] {
        let err = policy
            .check_read(&canonicalize_nearest(outside), outside, true)
            .expect_err("outside the roots must be refused")
            .to_string();
        assert!(err.contains("strictly confined"), "{err}");
    }
    // And nothing is writable — with no execution there is nothing that needs a
    // writable /tmp.
    assert!(policy.writable_roots.is_empty());
}

/// The timeout still reaps the whole tree with a backend in the way.
///
/// Landlock adds no process wrapper — the shell is the direct child, confining
/// itself between fork and exec — so the existing group-kill reaches every
/// descendant exactly as it does unsandboxed. Kept as a marker-file test rather
/// than a pid probe because it also covers Seatbelt, which does interpose a
/// wrapper process: the grandchild answers only if it outlived the kill.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn timeout_kill_reaches_through_the_sandbox() {
    let Some(shell) = confined_shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = confined_ctx(dir.path(), SandboxMode::Write);
    ctx.enforce_timeout_floor = false;
    let grandchild = crate::test_env::Grandchild::new(dir.path());

    let command = grandchild.under_a_busy_leader(shell);
    use crate::Tool as _;
    let tool = crate::ShellTool::new(shell);
    let run = tool.execute(
        serde_json::json!({"command": command, "timeout_secs": 1}),
        &ctx,
    );
    let (result, ()) = tokio::join!(biased; run, grandchild.block_until_running());
    let out = result
        .expect_err("a killed command is not a successful one")
        .to_string();
    assert!(out.contains("timed out"), "{out}");

    assert!(
        !grandchild.is_alive().await,
        "the backgrounded grandchild survived the group kill"
    );
}

/// **The ssh / user-namespace failure class is gone, and a bare
/// "bad owner or permissions" must not be blamed on the sandbox any more.**
///
/// The old sandbox used an unprivileged user namespace that remapped the
/// invoking uid — every root-owned file read as `nobody`, and OpenSSH refused
/// any config file it couldn't vouch for, killing every `git push` over ssh.
/// No namespace means no misread ownership.
///
/// So the denial note for it is deleted too. On a machine with no namespace
/// involved, that message means the user's own `~/.ssh/config` really is
/// group-writable — a true local problem hrdr must report as-is rather than
/// editorialize over.
#[test]
fn an_ssh_ownership_complaint_is_no_longer_blamed_on_the_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let write = SandboxPolicy::for_agent(SandboxMode::Write, dir.path(), &[]);
    assert_eq!(
        sandbox_denial_note(
            &write,
            "Bad owner or permissions on /etc/ssh/ssh_config",
            true
        ),
        None,
        "no user namespace, no sandbox explanation to offer"
    );
}

/// A confined agent can commit its own work, proved against the real OS
/// backend rather than against the argv.
///
/// This is the reversal the redesign turns on: `.git` used to be subtracted
/// from a write sub-agent's mounts, so `git add`/`commit`/`update-ref` all
/// died on EROFS. An agent working in the user's project is now assumed to
/// have authority over that project, and a sub-agent told to commit its own
/// changes can. Asserted as a *property* of whatever backend this machine
/// runs, so re-introducing the lock on any of them fails here.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_confined_agent_can_commit_its_own_work() {
    let Some(shell) = confined_shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let repo = canonicalize_nearest(dir.path());
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .expect("git")
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "t@t"]);
    git(&["config", "user.name", "t"]);
    std::fs::write(repo.join("f.txt"), "before\n").unwrap();
    git(&["add", "f.txt"]);
    git(&["commit", "-qm", "init"]);
    if !repo.join(".git").is_dir() {
        return; // git unavailable — nothing to prove
    }

    let mut ctx = crate::ToolContext::new(repo.clone());
    ctx.sandbox = std::sync::Arc::new(SandboxPolicy::for_agent(SandboxMode::Write, &repo, &[]));
    let run = |command: String| {
        let ctx = ctx.clone();
        async move {
            use crate::Tool as _;
            crate::ShellTool::new(shell)
                .execute(serde_json::json!({"command": command}), &ctx)
                .await
                .map_err(|e| e.to_string())
                .unwrap_or_else(|e| e)
        }
    };

    let log = run("git log --oneline".to_string()).await;
    assert!(log.contains("init"), "history stays readable: {log}");

    let edit = run("printf after > f.txt".to_string()).await;
    assert!(!edit.to_lowercase().contains("read-only"), "{edit}");

    // The line that matters. Staging writes the index; committing writes an
    // object and moves a ref. Both live in `.git`, and both must work.
    let commit = run("git add f.txt && git commit -qm mine".to_string()).await;
    assert!(
        !commit.to_lowercase().contains("read-only"),
        "a confined agent must be able to commit: {commit}"
    );
    let head = git(&["log", "--oneline"]);
    assert_eq!(
        String::from_utf8_lossy(&head.stdout).lines().count(),
        2,
        "the commit landed"
    );

    // A ref write directly, the other way in.
    let ref_write = run("git update-ref refs/heads/scratch HEAD".to_string()).await;
    assert!(
        !ref_write.to_lowercase().contains("read-only"),
        "ref writes work too: {ref_write}"
    );
}

/// **A confined shell still reaches the network, in every mode.** Proved
/// against the real backend — the old sandbox used a private network namespace,
/// so a `/dev/tcp` connect to a listener on the host's own loopback found
/// nothing. No namespace means a bare connect reaches what is actually there.
///
/// The listener is one this test bound itself, so nothing external is needed
/// and a CI runner with no egress cannot fail it for the wrong reason. Never
/// accepted, deliberately: the kernel completes the handshake out of the listen
/// backlog, so there is no server thread to start or join.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_confined_shell_still_reaches_the_network() {
    let Some(shell) = confined_shell() else {
        return;
    };
    if shell != crate::Shell::Bash {
        return; // the probe is bash's `/dev/tcp`; POSIX sh has no equivalent
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("loopback listener");
    let port = listener.local_addr().unwrap().port();
    let probe = format!("exec 3<>/dev/tcp/127.0.0.1/{port} && echo CONNECTED");
    let host = std::process::Command::new("bash")
        .args(["-c", &probe])
        .output()
        .expect("bash");
    if !host.status.success() {
        return; // a bash without `--enable-net-redirections` proves nothing
    }

    let dir = tempfile::tempdir().unwrap();
    let mine = notices();
    for mode in [SandboxMode::Write, SandboxMode::Read] {
        let policy = SandboxPolicy::for_agent(mode, dir.path(), &[]);
        let mut cmd = sandboxed_shell_command(shell, &probe, &policy, &mine, true);
        cmd.current_dir(dir.path());
        let out = cmd.output().await.unwrap();
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("CONNECTED"),
            "{mode} must not confine the network: {out:?}"
        );
    }
}

/// Every notice assertion below owns its own channel, so none of them can
/// interleave with another — which is what the process-global cell used to
/// need a test-only mutex for.
fn notices() -> SandboxNotices {
    SandboxNotices::default()
}

/// Take every queued notice, not just the first: a command can queue the
/// truncate notice and a dropped-root notice together.
#[cfg(target_os = "linux")]
fn drain(notices: &SandboxNotices) -> Vec<String> {
    let mut out = Vec::new();
    while let Some(notice) = notices.take() {
        out.push(notice);
    }
    out
}

/// Landlock really does block a write outside the roots.
///
/// The backend is forced rather than detected, so this arm runs on a kernel
/// without the LSM too. The policy is a struct literal because a `for_agent`
/// policy makes `env::temp_dir()` writable and the "outside" tempdir with it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn landlock_blocks_writes_outside_roots() {
    if !std::fs::read_to_string("/sys/kernel/security/lsm")
        .unwrap_or_default()
        .contains("landlock")
    {
        return; // best-effort: exercise the real backend when available
    }
    let Some(shell) = crate::Shell::detect() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let policy = SandboxPolicy {
        mode: SandboxMode::Write,
        writable_roots: vec![canonicalize_nearest(dir.path())],
        readable_roots: Vec::new(),
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    };

    let target = outside.path().join("escaped");
    let mut cmd = shell_command_with_backend(
        OsSandboxBackend::Landlock,
        shell,
        &format!("echo x > {}", target.display()),
        &policy,
        &notices(),
        true,
    );
    cmd.current_dir(dir.path());
    let out = cmd.output().await.unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(!out.status.success(), "the write was allowed: {stderr}");
    assert!(stderr.contains("Permission denied"), "{stderr}");
    assert!(!target.exists(), "the write landed anyway");

    // …and the cwd stays writable, or no agent could work at all.
    let inside = dir.path().join("mine");
    let mut cmd = shell_command_with_backend(
        OsSandboxBackend::Landlock,
        shell,
        &format!("echo x > {}", inside.display()),
        &policy,
        &notices(),
        true,
    );
    cmd.current_dir(dir.path());
    let out = cmd.output().await.unwrap();
    assert!(
        out.status.success(),
        "the cwd write was blocked: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(std::fs::read_to_string(&inside).unwrap().trim(), "x");
}

/// Decided in the pure `landlock_truncate_notice`; queued through the backend
/// by `landlock_command_queues_the_truncate_notice_only_below_v3`.
#[cfg(target_os = "linux")]
#[test]
fn landlock_abi_before_v3_is_noticed_for_truncate() {
    use landlock::ABI;

    use super::backend_linux::{
        LANDLOCK_TRUNCATE_NOTICE,
        landlock_truncate_notice,
    };

    assert_eq!(
        landlock_truncate_notice(ABI::V1),
        Some(LANDLOCK_TRUNCATE_NOTICE)
    );
    assert_eq!(
        landlock_truncate_notice(ABI::V2),
        Some(LANDLOCK_TRUNCATE_NOTICE)
    );
    assert_eq!(landlock_truncate_notice(ABI::V3), None);
    assert_eq!(landlock_truncate_notice(ABI::V5), None);
    assert_eq!(landlock_truncate_notice(ABI::V10), None);
    assert!(LANDLOCK_TRUNCATE_NOTICE.contains("truncate"));
    assert!(LANDLOCK_TRUNCATE_NOTICE.contains("6.2"));
}

/// The truncate degradation actually reaches an agent's notice queue through
/// the backend: once below ABI v3, never from v3 on (or when the probe could
/// not tell).
#[cfg(target_os = "linux")]
#[test]
fn landlock_command_queues_the_truncate_notice_only_below_v3() {
    use landlock::ABI;

    use super::backend_linux::{
        LANDLOCK_TRUNCATE_NOTICE,
        landlock_command,
    };

    let policy = SandboxPolicy {
        mode: SandboxMode::Write,
        writable_roots: Vec::new(),
        readable_roots: Vec::new(),
        cache_roots: Vec::new(),
        wrap_tool_results: false,
        dropped_default_roots: Vec::new(),
    };
    let below = notices();
    let _ = landlock_command(crate::Shell::Bash, "true", &policy, &below, Some(ABI::V2));
    let _ = landlock_command(crate::Shell::Bash, "true", &policy, &below, Some(ABI::V2));
    assert_eq!(
        below.take().as_deref(),
        Some(LANDLOCK_TRUNCATE_NOTICE),
        "ABI below v3 must queue the truncate notice"
    );
    assert_eq!(below.take(), None, "and only once per agent");

    let at_v3 = notices();
    let _ = landlock_command(crate::Shell::Bash, "true", &policy, &at_v3, Some(ABI::V3));
    assert_eq!(at_v3.take(), None, "ABI v3 has the truncate right");

    let unknown = notices();
    let _ = landlock_command(crate::Shell::Bash, "true", &policy, &unknown, None);
    assert_eq!(
        unknown.take(),
        None,
        "an unanswered probe must not claim the kernel is too old"
    );
}

/// With no backend the command runs unconfined — allowed, but only ever
/// once the user has been told, and only told once *to that agent*.
#[test]
fn no_backend_emits_the_not_confined_notice_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut policy = SandboxPolicy::for_agent(SandboxMode::Write, dir.path(), &[]);
    // The subject here is the backend notice; dropped-default-root notices are
    // their own case.
    policy.dropped_default_roots.clear();
    let mine = notices();

    let _cmd = shell_command_with_backend(
        OsSandboxBackend::None,
        crate::Shell::Bash,
        "true",
        &policy,
        &mine,
        true,
    );
    assert_eq!(
        mine.take().as_deref(),
        Some(NO_OS_SANDBOX_NOTICE),
        "the first unconfined command must say so"
    );

    let _cmd = shell_command_with_backend(
        OsSandboxBackend::None,
        crate::Shell::Bash,
        "true",
        &policy,
        &mine,
        true,
    );
    assert_eq!(
        mine.take(),
        None,
        "the same notice must not repeat every command"
    );

    // The recurrence is what gets silenced, never the sibling: a second
    // agent running unconfined is told, whatever the first was told.
    let sibling = notices();
    let _cmd = shell_command_with_backend(
        OsSandboxBackend::None,
        crate::Shell::Bash,
        "true",
        &policy,
        &sibling,
        true,
    );
    assert_eq!(sibling.take().as_deref(), Some(NO_OS_SANDBOX_NOTICE));
}

#[test]
fn sandbox_notice_is_take_once_per_agent() {
    let msg = "sandbox: test notice — take once".to_string();
    let mine = notices();
    mine.set(msg.clone());
    assert_eq!(mine.take().as_deref(), Some(msg.as_str()));
    assert_eq!(mine.take(), None);
    // The same message never notices twice to the same agent…
    mine.set(msg.clone());
    assert_eq!(mine.take(), None);
    // …and a sibling's queue knows nothing about any of that.
    let sibling = notices();
    sibling.set(msg.clone());
    assert_eq!(sibling.take().as_deref(), Some(msg.as_str()));
}

/// The one remaining notice is pinned bytes: it is what the user reads when
/// there is no OS confinement at all, and it must not soften into something
/// that could be mistaken for "confined".
///
/// One, now, because every other degradation notice described a fallback that
/// no longer exists — Landlock absent, jail's read mounts gone. A backend is
/// available or it is not.
#[test]
fn the_unconfined_notice_says_exactly_what_is_not_confined() {
    assert_eq!(
        NO_OS_SANDBOX_NOTICE,
        "sandbox: no OS-level sandbox is available on this system — shell commands are NOT \
             OS-confined; the file tools remain guarded. Use --sandbox none to silence this."
    );
}

/// The directory a command may start in is `$HOME`, then `%USERPROFILE%`, then
/// `std::env::home_dir()`: the first that is an absolute existing directory; a
/// missing, relative, nonexistent or non-directory value falls through or is
/// refused.
#[test]
fn program_start_dir_requires_an_absolute_existing_directory() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        super::program_start_dir_from(Some(dir.path().as_os_str().to_os_string()), None, None),
        Some(dir.path().to_path_buf())
    );
    assert_eq!(
        super::program_start_dir_from(Some(std::ffi::OsString::from("relative-home")), None, None),
        None,
        "a relative home would resolve against the current directory"
    );
    let missing = dir.path().join("does-not-exist");
    assert_eq!(
        super::program_start_dir_from(Some(missing.clone().into_os_string()), None, None),
        None,
        "a missing home directory cannot be a working directory"
    );
    let file = dir.path().join("a-file");
    std::fs::write(&file, "x").unwrap();
    assert_eq!(
        super::program_start_dir_from(Some(file.into_os_string()), None, None),
        None,
        "a file is not a directory"
    );
    assert_eq!(super::program_start_dir_from(None, None, None), None);
    // A relative or missing HOME falls through to a valid USERPROFILE.
    let other = tempfile::tempdir().unwrap();
    assert_eq!(
        super::program_start_dir_from(
            Some(std::ffi::OsString::from("relative-home")),
            Some(other.path().as_os_str().to_os_string()),
            None,
        ),
        Some(other.path().to_path_buf()),
        "an unusable HOME falls through to USERPROFILE"
    );
    assert_eq!(
        super::program_start_dir_from(
            Some(dir.path().as_os_str().to_os_string()),
            Some(other.path().as_os_str().to_os_string()),
            None,
        ),
        Some(dir.path().to_path_buf()),
        "an absolute existing HOME wins over USERPROFILE"
    );
    // Without a usable HOME or USERPROFILE, the standard home directory is the
    // last source, and still has to be an absolute existing directory.
    let std_home = tempfile::tempdir().unwrap();
    assert_eq!(
        super::program_start_dir_from(None, None, Some(std_home.path().to_path_buf())),
        Some(std_home.path().to_path_buf()),
        "the standard home directory is used when HOME and USERPROFILE are unusable"
    );
    assert_eq!(
        super::program_start_dir_from(
            Some(std::ffi::OsString::from("relative-home")),
            None,
            Some(std_home.path().to_path_buf()),
        ),
        Some(std_home.path().to_path_buf()),
        "an unusable HOME falls through to the standard home directory"
    );
    assert_eq!(
        super::program_start_dir_from(None, None, Some(missing)),
        None,
        "a missing standard home directory cannot be a working directory"
    );
}

/// The value `cmd` explicitly sets for `key` (`None` when it inherits `key`).
fn cmd_env(cmd: &tokio::process::Command, key: &str) -> Option<std::ffi::OsString> {
    cmd.as_std()
        .get_envs()
        .filter(|(k, _)| k.eq_ignore_ascii_case(std::ffi::OsStr::new(key)))
        .last()
        .and_then(|(_, v)| v.map(ToOwned::to_owned))
}

#[test]
fn read_policy_grants_only_private_cache_root() {
    let dir = tempfile::tempdir().unwrap();
    let outside_temp = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let output = tempfile::tempdir().unwrap();
    let policy = SandboxPolicy::for_agent_with_dirs(
        SandboxMode::Read,
        dir.path(),
        &[],
        scratch.path(),
        output.path(),
    );
    assert_eq!(policy.mode, SandboxMode::Read);
    assert_eq!(policy.writable_roots.len(), 1, "exactly one writable root");
    assert_eq!(policy.cache_roots, policy.writable_roots);
    #[cfg(unix)]
    assert_eq!(
        policy.cache_roots[0],
        canonicalize_nearest(&scratch.path().join("read")),
        "the root sits under the passed scratch on Unix"
    );
    #[cfg(windows)]
    {
        let profile = std::env::var_os("USERPROFILE")
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_absolute())
            .expect("test-support redirects USERPROFILE to an absolute path");
        let parent = super::scratch::windows_read_parent_from_profile(&profile);
        assert!(
            policy.cache_roots[0].starts_with(parent.canonicalize().as_deref().unwrap_or(&parent)),
            "the root sits under LocalLow\\hrdr on Windows, got {:?}",
            policy.cache_roots[0]
        );
    }
    let root = policy.cache_roots[0].clone();
    assert!(root.join("npm-cache").is_dir(), "npm-cache subdir exists");
    assert!(root.join("tmp").is_dir(), "tmp subdir exists");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        for sub in ["", "npm-cache", "tmp"] {
            let mode = std::fs::metadata(root.join(sub))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700, "{sub} must be 0700");
        }
    }
    assert!(policy.dropped_default_roots.is_empty());
    assert!(policy.project_writable_roots().is_empty());

    check_write(&policy, &root.join("npm-cache/probe")).unwrap();
    check_write(&policy, &root.join("tmp/scratch-file")).unwrap();
    let cwd_err = check_write(&policy, &dir.path().join("out.txt"))
        .unwrap_err()
        .to_string();
    assert!(
        cwd_err.contains(&crate::display_path(&root, true)),
        "{cwd_err}"
    );
    assert!(
        !cwd_err.contains("You may write only under: ,"),
        "{cwd_err}"
    );
    assert!(!cwd_err.contains("cargo, npm, pip"), "{cwd_err}");
    check_write(&policy, &outside_temp.path().join("out.txt")).unwrap_err();
    check_write(&policy, &scratch.path().join("outside-root.txt")).unwrap_err();

    // Rebuilding the policy (e.g. `set_cwd` to a new workspace) keeps the same
    // scratch root, and a `Jail` policy never gets it.
    let elsewhere = tempfile::tempdir().unwrap();
    let moved = SandboxPolicy::for_agent_with_dirs(
        SandboxMode::Read,
        elsewhere.path(),
        &[],
        scratch.path(),
        output.path(),
    );
    assert_eq!(moved.writable_roots, policy.writable_roots);
    check_write(&moved, &elsewhere.path().join("out.txt")).unwrap_err();
    let jail = SandboxPolicy::for_agent_with_dirs(
        SandboxMode::Jail,
        dir.path(),
        &[],
        scratch.path(),
        output.path(),
    );
    assert!(jail.writable_roots.is_empty() && jail.cache_roots.is_empty());
    // None mode stays unconfined and unlabelled.
    let none = SandboxPolicy::for_agent_with_dirs(
        SandboxMode::None,
        dir.path(),
        &[],
        scratch.path(),
        output.path(),
    );
    assert!(none.writable_roots.is_empty() && none.cache_roots.is_empty());
}

/// A confined mode with no writable roots refuses writes without rendering the
/// empty-root sentence — `Jail` has none by design, and the message must not
/// read "You may write only under: ." with nothing after the colon.
#[test]
fn jail_check_write_names_no_empty_root_list() {
    let dir = tempfile::tempdir().unwrap();
    let policy = SandboxPolicy::for_agent_with_dirs(
        SandboxMode::Jail,
        dir.path(),
        &[],
        dir.path(),
        dir.path(),
    );
    assert!(policy.writable_roots.is_empty() && policy.cache_roots.is_empty());
    let err = check_write(&policy, &dir.path().join("out.txt"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("jail mode allows no writes"), "{err}");
    assert!(!err.contains("You may write only under: ."), "{err}");
}

/// Both failure injections here rely on `scratch` being honoured: on Windows
/// `read_scratch_root` ignores it for the `OnceLock`-cached `LocalLow` root, so
/// the test is Unix-only by construction.
#[cfg(unix)]
#[test]
fn read_policy_omits_cache_root_it_cannot_create_or_that_touches_private_dirs() {
    // A regular file where `<scratch>/read` would go makes the scratch root
    // uncreatable: fall back to granting nothing.
    let dir = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    std::fs::write(scratch.path().join("read"), b"not a directory").unwrap();
    let fallback = SandboxPolicy::for_agent_with_dirs(
        SandboxMode::Read,
        dir.path(),
        &[],
        scratch.path(),
        scratch.path(),
    );
    assert!(fallback.writable_roots.is_empty() && fallback.cache_roots.is_empty());
    let err = check_write(&fallback, &dir.path().join("out.txt"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("nothing is writable"), "{err}");
    assert!(!err.contains("You may write only under"), "{err}");

    // A scratch root inside hrdr's own private data dir would open that
    // directory to writes and must be dropped.
    if let Ok(private_data) = hjkl_xdg::data_dir("hrdr") {
        let private_fallback = SandboxPolicy::for_agent_with_dirs(
            SandboxMode::Read,
            dir.path(),
            &[],
            &private_data,
            scratch.path(),
        );
        assert!(
            private_fallback.writable_roots.is_empty() && private_fallback.cache_roots.is_empty(),
            "a read cache root inside hrdr's data dir must never be granted"
        );
    }
}

#[test]
fn shell_env_sets_private_cache_only_in_read_mode() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    // Never spawned: only `Command::get_envs` is inspected, so every backend arm
    // is reachable on every OS.
    for backend in [
        OsSandboxBackend::Landlock,
        OsSandboxBackend::Seatbelt,
        OsSandboxBackend::LowIntegrity,
        OsSandboxBackend::None,
    ] {
        for mode in [
            SandboxMode::Read,
            SandboxMode::Write,
            SandboxMode::Jail,
            SandboxMode::None,
        ] {
            let policy = SandboxPolicy::for_agent_with_dirs(
                mode,
                dir.path(),
                &[],
                scratch.path(),
                scratch.path(),
            );
            let cmd = shell_command_with_backend(
                backend,
                crate::Shell::Bash,
                "echo hi",
                &policy,
                &notices(),
                true,
            );
            if mode == SandboxMode::Read {
                let root = policy.cache_roots.first().expect("Read has a cache root");
                assert_eq!(
                    cmd_env(&cmd, "npm_config_cache"),
                    Some(root.join("npm-cache").into_os_string()),
                    "{backend:?} {mode:?}"
                );
                for key in ["TMPDIR", "TMP", "TEMP"] {
                    assert_eq!(
                        cmd_env(&cmd, key),
                        Some(root.join("tmp").into_os_string()),
                        "{backend:?} {key}"
                    );
                }
            } else {
                assert_eq!(
                    cmd_env(&cmd, "npm_config_cache"),
                    None,
                    "{backend:?} {mode:?}"
                );
                if mode != SandboxMode::Write {
                    assert_eq!(cmd_env(&cmd, "TMPDIR"), None, "{backend:?} {mode:?}");
                }
            }
        }

        // A Read policy whose cache root is absent sets NO cache or temp
        // override, even when `writable_roots` is non-empty.
        let bare_read = SandboxPolicy {
            mode: SandboxMode::Read,
            cache_roots: Vec::new(),
            writable_roots: vec![dir.path().to_path_buf()],
            readable_roots: Vec::new(),
            dropped_default_roots: Vec::new(),
            wrap_tool_results: false,
        };
        let cmd = shell_command_with_backend(
            backend,
            crate::Shell::Bash,
            "echo hi",
            &bare_read,
            &notices(),
            true,
        );
        assert_eq!(cmd_env(&cmd, "npm_config_cache"), None);
        assert_eq!(cmd_env(&cmd, "TMPDIR"), None);
    }
}

/// A real confined Read shell writes inside `$npm_config_cache` and `$TMPDIR`
/// and is refused in the workspace and a foreign temp dir.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn read_shell_writes_private_cache_and_temp_but_not_workspace() {
    let shell = match detect_backend() {
        OsSandboxBackend::Landlock
            if std::fs::read_to_string("/sys/kernel/security/lsm")
                .unwrap_or_default()
                .contains("landlock") =>
        {
            crate::Shell::detect()
        }
        OsSandboxBackend::Seatbelt => crate::Shell::detect(),
        _ => None,
    };
    let Some(shell) = shell else {
        return; // best-effort: exercise the real backend when available
    };
    // Isolate the policy's private root inside a tempdir we delete on drop, so
    // the test leaves nothing in the process-wide session scratch.
    let scratch_base = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let policy = SandboxPolicy::for_agent_with_dirs(
        SandboxMode::Read,
        dir.path(),
        &[],
        scratch_base.path(),
        scratch_base.path(),
    );
    let root = policy.cache_roots.first().expect("read cache root").clone();
    assert!(
        root.starts_with(canonicalize_nearest(scratch_base.path())),
        "this test needs a private root per tempdir: {root:?}"
    );
    let mut ctx = crate::ToolContext::new(dir.path().to_path_buf());
    ctx.cwd = canonicalize_nearest(dir.path());
    ctx.sandbox = std::sync::Arc::new(policy);

    let out = run_real_shell(
        shell,
        &ctx,
        "echo cache > \"$npm_config_cache/probe\" && echo tmp > \"$TMPDIR/probe\" \
         && cat \"$npm_config_cache/probe\" \"$TMPDIR/probe\"",
    )
    .await;
    assert!(!out.contains("[exit status"), "{out}");
    assert_eq!(
        std::fs::read_to_string(root.join("npm-cache/probe"))
            .unwrap()
            .trim(),
        "cache"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("tmp/probe"))
            .unwrap()
            .trim(),
        "tmp"
    );

    let refused = |out: &str| {
        out.contains("Read-only file system")
            || out.contains("Permission denied")
            || out.contains("Operation not permitted")
    };
    let cwd_out = run_real_shell(shell, &ctx, "echo x > workspace-escape").await;
    assert!(refused(&cwd_out), "cwd write must be refused: {cwd_out}");
    assert!(!dir.path().join("workspace-escape").exists());
    assert!(
        !canonicalize_nearest(dir.path())
            .join("workspace-escape")
            .exists()
    );

    let target = outside.path().join("outside-escape");
    let outside_out = run_real_shell(shell, &ctx, &format!("echo x > {}", target.display())).await;
    assert!(
        refused(&outside_out),
        "outside write must be refused: {outside_out}"
    );
    assert!(!target.exists(), "the outside write landed anyway");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn run_real_shell(shell: crate::Shell, ctx: &crate::ToolContext, command: &str) -> String {
    use crate::Tool as _;
    crate::ShellTool::new(shell)
        .execute(
            serde_json::json!({"command": command, "timeout_secs": 60, "description": "probe"}),
            ctx,
        )
        .await
        .unwrap()
}
