//! The package-manager caches a write policy grants, so that builds and
//! dependency fetches work.

use std::path::{
    Path,
    PathBuf,
};

use super::home_dir;

/// `$var` as a directory, if it is set to a non-empty absolute path.
///
/// Absolute on purpose: a relative `CARGO_HOME` would resolve against whatever
/// cwd this process happens to have, which is not what the tool that reads it
/// will resolve it against.
pub(super) fn env_dir(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// `$var` if set (see [`env_dir`]), else `<home>/<fallback>`.
///
/// **Resolving the override is not a nicety.** A hardcoded `~/.cargo/registry`
/// on a machine with `CARGO_HOME=/opt/cargo` grants nothing at all, and the
/// build then fails with exactly the confusing EROFS the grant exists to
/// prevent — silently, because the default *looks* present.
pub(super) fn tool_home(var: &str, fallback: &str, home: Option<&Path>) -> Option<PathBuf> {
    env_dir(var).or_else(|| home.map(|h| h.join(fallback)))
}

/// Directories a package manager must be able to write for ordinary project
/// work — `cargo build`, `npm i`, `go build`, `mvn`, `pip install` — to succeed
/// under [`SandboxMode::Write`].
///
/// **The common case must work out of the box.** `sandbox_writable_roots` and
/// `--sandbox-writable-root` are the escape hatch for a bespoke layout, not the
/// mechanism by which mainstream tooling becomes usable. Two failures verified
/// under a sandbox with only cwd/temp/scratch/output writable:
///
/// ```text
/// error: failed to open `~/.cargo/registry/cache/…/anyhow-1.0.75.crate`
/// Caused by: Read-only file system (os error 30)
/// ```
/// ```text
/// npm error code EROFS
/// npm error path /home/…/.npm/_cacache/tmp/0b23206c
/// ```
///
/// Note *where* cargo fails: the download succeeded, and it died writing the
/// crate into the cache. A build whose dependencies happen to be cached passes,
/// so this works on a warm machine and fails on a cold one — or the first time a
/// dependency is added. The npm case is [`sandbox_denial_note`]'s founding incident
/// reproduced exactly.
///
/// One cross-cutting entry does most of the work — `$XDG_CACHE_HOME`, plus
/// `~/Library/Caches` on macOS — covering pip, uv, deno, `go-build`, yarn v1,
/// composer, node-gyp and cabal. The rest of the list is the non-XDG holdouts.
///
/// **Never grant a tool's home directory, only its cache.** Verified, not
/// assumed: `~/.local/share/uv/` holds `credentials/` beside its data,
/// `~/.nuget/` holds config beside `packages/`, `~/.cargo/credentials.toml` is
/// commonly a symlink to a secret store, and `~/.m2/settings.xml`,
/// `~/.gradle/gradle.properties`, `~/.gem/credentials`, `~/.bundle/config` and
/// `~/.composer/auth.json` are all credential-bearing. `~/.npm` is the one safe
/// whole grant (`_cacache`, `_logs`, `_npx`, `_prebuilds`; config lives in
/// `~/.npmrc`, outside it) — worth saying so, so nobody tidies the list into
/// symmetry.
///
/// **Deliberately excluded: anything that puts a binary on `PATH`** —
/// `$CARGO_HOME/bin`, `$GOPATH/bin`, `~/.local/bin`, `~/.bun/bin`, and
/// `$PNPM_HOME` itself (which is pnpm's global *bin* dir; only its `store`
/// subdirectory is granted). A binary on `PATH` is a persistence vector: the next
/// command the *user* runs could be the agent's. So `cargo install` and
/// `go install` fail by default, with [`sandbox_denial_note`] naming the flag —
/// installing a tool is machine setup, not project work. Language toolchain
/// managers (`~/.nvm`, `~/.pyenv`, `~/.rbenv`, `~/.asdf`, uv's managed pythons)
/// are out for the same reason.
///
/// `$RUSTUP_HOME/toolchains` is the deliberate exception: a `rust-toolchain.toml`
/// pinning an uninstalled version makes `cargo build` itself fail on a fresh
/// checkout, which is project work. The download is checksum-verified and those
/// binaries are not on `PATH` (the rustup shims in `$CARGO_HOME/bin` are, and
/// stay excluded). `settings.toml` stays out, so the default toolchain cannot be
/// switched.
///
/// **The risk being accepted, stated.** Permanently writable caches escape the
/// project boundary durably: poison `~/.cargo/registry` and builds in *other*
/// projects are affected, including ones the user later runs by hand. What blunts
/// it enough to accept is that both caches are content-addressed and
/// integrity-checked — cargo verifies `.crate` files against the index checksum
/// before extraction, npm's `_cacache` is keyed by integrity hash — so writing
/// garbage there fails verification rather than executing. And an agent with
/// `shell`, a network and a writable cwd can already add a dependency whose
/// `build.rs` does anything, so this is a second route to something already
/// reachable, not a new capability.
///
/// [`SandboxMode::Write`]: super::SandboxMode::Write
/// [`sandbox_denial_note`]: super::sandbox_denial_note
pub fn package_cache_roots() -> Vec<PathBuf> {
    let home = home_dir();
    let home = home.as_deref();
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut add = |p: Option<PathBuf>| {
        if let Some(p) = p {
            roots.push(p);
        }
    };
    let under = |dir: &str| home.map(|h| h.join(dir));
    // A cache that IS the tool's home directory (`~/.npm`, `~/.stack`) has no
    // parent marker to test, so its ecosystem is detected on `PATH` instead —
    // see [`ensure_cache_root`] for why the two rules differ.
    let installed = |cmd: &str, p: Option<PathBuf>| p.filter(|_| command_on_path(cmd));

    // Cross-cutting.
    add(tool_home("XDG_CACHE_HOME", ".cache", home));
    if cfg!(target_os = "macos") {
        add(under("Library/Caches"));
    }

    // Rust.
    let cargo = tool_home("CARGO_HOME", ".cargo", home);
    add(cargo.as_ref().map(|c| c.join("registry")));
    add(cargo.as_ref().map(|c| c.join("git")));
    let rustup = tool_home("RUSTUP_HOME", ".rustup", home);
    for sub in ["toolchains", "downloads", "tmp", "update-hashes"] {
        add(rustup.as_ref().map(|r| r.join(sub)));
    }

    // Node.
    add(installed("npm", under(".npm")));
    add(installed("node", under(".node-gyp")));
    add(env_dir("PNPM_HOME").map(|p| p.join("store")));
    add(under(".local/share/pnpm/store"));
    add(under("Library/pnpm/store"));
    add(installed("pnpm", under(".pnpm-store")));
    add(under(".yarn/berry/cache"));
    add(under(".bun/install/cache"));
    add(env_dir("DENO_DIR"));

    // Python.
    add(env_dir("UV_CACHE_DIR"));
    add(env_dir("PIP_CACHE_DIR"));
    add(under(".local/share/pypoetry/venvs"));
    add(under(".local/share/pipx"));

    // Go.
    add(env_dir("GOCACHE"));
    add(env_dir("GOMODCACHE").or_else(|| {
        env_dir("GOPATH")
            .or_else(|| under("go"))
            .map(|p| p.join("pkg").join("mod"))
    }));

    // JVM.
    add(under(".m2/repository"));
    let gradle = tool_home("GRADLE_USER_HOME", ".gradle", home);
    add(gradle.as_ref().map(|g| g.join("caches")));
    add(gradle.as_ref().map(|g| g.join("wrapper")));

    // .NET.
    add(env_dir("NUGET_PACKAGES").or_else(|| under(".nuget/packages")));

    // Ruby.
    add(under(".local/share/gem"));
    add(under(".gem/ruby"));
    add(under(".bundle/cache"));

    // PHP — the default is XDG; only an override needs naming.
    add(env_dir("COMPOSER_HOME").map(|c| c.join("cache")));

    // Dart.
    add(env_dir("PUB_CACHE").or_else(|| installed("dart", under(".pub-cache"))));

    // Elixir.
    add(under(".hex/packages"));
    add(installed("mix", under(".mix")));

    // Haskell.
    add(env_dir("STACK_ROOT").or_else(|| installed("stack", under(".stack"))));
    add(under(".cabal/packages"));

    roots.retain(|root| ensure_cache_root(root));
    roots
}

/// Whether `root` is a usable grant: it exists, or this created it.
///
/// **Creating it is what makes the grant real.** The OS layer can only confine a
/// path that exists — Landlock resolves a rule by opening it — so an absent root
/// is silently dropped, and the package manager cannot create it either, because
/// its parent is not writable. On a fresh machine `~/.npm` does not exist yet, so
/// the first `npm i` would fail with the same EROFS as if nothing had been
/// granted, *despite* the default being present.
///
/// Only when the immediate parent already exists, which is the line between
/// completing a layout and inventing one: `~/.cargo` exists exactly when cargo is
/// installed, so `~/.cargo/registry` is created on a machine that builds Rust and
/// skipped on one that never will. Without that, hrdr would scatter two dozen
/// empty package-manager directories through the home of anyone who runs it once.
/// The cost is bounded and named: a tool installed but never yet run — `mvn` with
/// no `~/.m2` — fails its first fetch with [`sandbox_denial`] pointing at
/// `--sandbox-writable-root`.
///
/// The rule needs a companion for the caches that ARE a tool's home directory
/// (`~/.npm`, `~/.stack`): their parent is `$HOME`, which always exists, so
/// parent-existence proves nothing and [`package_cache_roots`] gates those on the
/// tool being on `PATH` instead.
///
/// Failures are ignored, so a read-only `$HOME` degrades rather than aborting.
pub(super) fn ensure_cache_root(root: &Path) -> bool {
    if root.is_dir() {
        return true;
    }
    if root.parent().is_some_and(Path::is_dir) {
        let _ = std::fs::create_dir_all(root);
    }
    root.is_dir()
}

/// Whether `cmd` is an executable file on `PATH` — a `which(1)` with no
/// subprocess, used to decide whether an ecosystem exists on this machine.
///
/// Deliberately does not consult a shell: aliases and functions are not what a
/// package manager's own child process will find, and spawning one per lookup at
/// session start would cost more than every stat here combined.
fn command_on_path(cmd: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let candidate = dir.join(cmd);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::metadata(&candidate)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        }
        #[cfg(not(unix))]
        {
            // No mode bits to test; PATHEXT-suffixed names are what exists.
            candidate.is_file()
                || ["exe", "cmd", "bat"]
                    .iter()
                    .any(|ext| candidate.with_extension(ext).is_file())
        }
    })
}
