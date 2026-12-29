//! The macOS backend: `sandbox-exec` and its generated Seatbelt profile. Built
//! on every platform, so the profile's tests run off macOS.

#[cfg(target_os = "macos")]
use std::path::Path;
use std::path::PathBuf;

#[cfg(target_os = "macos")]
use super::OsSandboxBackend;
use super::{
    SandboxMode,
    SandboxPolicy,
};

#[cfg(target_os = "macos")]
pub(super) fn detect_backend_uncached() -> OsSandboxBackend {
    if Path::new(SEATBELT_PROGRAM).exists() {
        OsSandboxBackend::Seatbelt
    } else {
        OsSandboxBackend::None
    }
}

/// macOS's sandbox wrapper, by absolute path.
///
/// Pinned rather than looked up on `PATH` — exactly as Codex does
/// (`MACOS_PATH_TO_SEATBELT_EXECUTABLE`) — so a poisoned `PATH` cannot swap the
/// confinement for a same-named no-op. If `/usr/bin/sandbox-exec` itself has
/// been tampered with, whoever did it already had root.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) const SEATBELT_PROGRAM: &str = "/usr/bin/sandbox-exec";

/// The full `sandbox-exec` argv (everything after `argv[0]`): the generated
/// profile, then the shell invocation it applies to.
///
/// There is no `--chdir` to pass — Seatbelt only filters syscalls, so the child
/// inherits the cwd the caller sets on the `Command`, and stdio, exit status,
/// timeouts and group-kill are untouched.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn seatbelt_args(
    policy: &SandboxPolicy,
    shell: crate::Shell,
    cmd_str: &str,
) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec![
        "-p".into(),
        seatbelt_profile(policy.mode, policy).into(),
        "--".into(),
        shell.program().into(),
    ];
    args.extend(shell.invoke_args().iter().map(std::ffi::OsString::from));
    args.push(cmd_str.into());
    args
}

/// The SBPL profile for `mode` (§4 slice 8, verbatim): deny by default, allow
/// the process machinery a shell needs, then open exactly the file access the
/// mode grants.
///
/// `Write` and `Read` both read everywhere and write only under the policy's
/// writable roots (`Read` carries only its private cache/temp root, or nothing
/// when that could not be created); `Jail` narrows reads to the system
/// directories an interpreter or compiler needs plus the readable roots, and
/// grants no writes at all. The network is always allowed: no mode confines it.
///
/// **Caveat carried from the spec:** the `Read` variant is author-written and
/// **unvalidated** — no Mac was available when this landed, so it has never
/// been run. The `Write` variant is also a coarsening of Codex's
/// `seatbelt_base_policy.sbpl` (broad `sysctl-read`/`mach-lookup`/`ipc-posix*`
/// in place of its enumerated names, and none of its `pseudo-tty`/`iokit-open`/
/// `user-preference-read` allowances), so real-world macOS runs may need
/// additions here.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn seatbelt_profile(mode: SandboxMode, policy: &SandboxPolicy) -> String {
    /// `(subpath "…")` per root, space-separated — SBPL's "this directory and
    /// everything beneath it" filter.
    ///
    /// A path is a quoted SBPL string, so a literal backslash or quote in it
    /// must be escaped or the profile either changes meaning or fails to
    /// parse (and a profile that fails to parse is a command that does not
    /// run — never a boundary that silently widens).
    fn subpaths(roots: &[PathBuf]) -> String {
        roots
            .iter()
            .map(|root| {
                let escaped = root
                    .to_string_lossy()
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"");
                format!("(subpath \"{escaped}\")")
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The public spelling of a canonicalized root: `/private/var/…` →
    /// `/var/…`. [`SandboxPolicy`] keeps only the canonical form (that is what
    /// makes the file-tool guard escape-proof), but Seatbelt matches the
    /// pathname a process passes to the syscall — which on macOS is the
    /// symlinked `/var/folders/…`, not the `/private/var/folders/…` that
    /// `canonicalize` resolves it to. A profile that grants only the canonical
    /// form denies every write through the public one. No-op for roots without
    /// the `/private/` prefix (the common case: a cwd or any path with no
    /// symlinked ancestor).
    fn literal_siblings(roots: &[PathBuf]) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for root in roots {
            let s = root.to_string_lossy();
            let Some(literal) = s.strip_prefix("/private") else {
                continue;
            };
            let candidate = PathBuf::from(literal);
            if !out.contains(&candidate) && !roots.contains(&candidate) {
                out.push(candidate);
            }
        }
        out
    }

    let mut profile = String::from(
        "(version 1)\n\
         (deny default)\n\
         (allow process-fork)\n\
         (allow process-exec*)\n\
         (allow signal)\n\
         (allow sysctl-read)\n\
         (allow mach-lookup)\n\
         (allow ipc-posix*)\n",
    );
    match mode {
        SandboxMode::Write | SandboxMode::Read => {
            profile.push_str("(allow file-read*)\n");
            // The standard devices stay open for writing even though they are
            // not writable roots: `2>/dev/null` is the one write every shell
            // command needs, and without it a sandboxed command fails with
            // "bash: /dev/null: Operation not permitted" — the exact error a
            // watch check (`cat … 2>/dev/null || …`) hit on macOS CI before
            // the roots line was ever reached. /dev/null discards, the rest
            // are generators; every real-world Seatbelt profile allows them.
            profile.push_str(
                "(allow file-write* (subpath \"/dev/null\") (subpath \"/dev/zero\") \
                 (subpath \"/dev/random\") (subpath \"/dev/urandom\"))\n",
            );
            // An empty root list must stay closed: `(allow file-write*)` with
            // no filter allows every write there is, so the line is omitted
            // and `(deny default)` answers instead. `Read` reaches this branch
            // only when its private cache root could not be created; otherwise
            // it grants just that one root (no project writes, and the device
            // line above is the only other exception).
            if !policy.writable_roots.is_empty() {
                // Grant the literal spellings too: the roots are canonicalized
                // (macOS resolves `/var` to `/private/var`), but Seatbelt
                // matches the pathname a process passes to the syscall —
                // `/var/folders/…` — which a `(subpath "/private/var/…")`
                // filter does not cover. Both name the same directory.
                let mut roots = policy.writable_roots.clone();
                roots.extend(literal_siblings(&policy.writable_roots));
                let writes = subpaths(&roots);
                profile.push_str(&format!("(allow file-write* {writes})\n"));
            }
        }
        SandboxMode::Jail => {
            let reads = subpaths(&policy.readable_roots);
            let reads = if reads.is_empty() {
                String::new()
            } else {
                format!(" {reads}")
            };
            profile.push_str(&format!(
                "(allow file-read* (subpath \"/usr\") (subpath \"/bin\") (subpath \"/sbin\")\n  \
                 (subpath \"/System\") (subpath \"/Library\") (subpath \"/private/etc\")\n  \
                 (subpath \"/dev\"){reads})\n"
            ));
        }
        // Unreachable: `sandboxed_shell_command` returns before it gets here.
        SandboxMode::None => {}
    }
    // Omission IS the denial here: the profile opens with `(deny default)`, so
    // an operation nothing allows is already refused, and an explicit
    // `(deny network*)` would add a line that changes no decision. Unlike the
    // `.git` case above there is no earlier `allow` to subtract from — that one
    // needs its trailing `deny` precisely because SBPL is last-match-wins and
    // `(allow file-write* …)` came first.
    // The network is never confined, in any mode — so this is unconditional
    // rather than a policy question.
    profile.push_str("(allow network*)\n");
    profile
}
