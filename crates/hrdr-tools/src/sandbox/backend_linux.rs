//! The Linux backend: Landlock rules the shell child applies to itself.

use std::os::unix::io::{AsFd as _, AsRawFd as _};
use std::path::Path;

use landlock::{PathBeneath, PathFd};

use super::{OsSandboxBackend, SandboxNotices, SandboxPolicy};

/// Linux: Landlock if the LSM is enabled, else nothing.
///
/// Kernel 5.13+ (July 2021). Below that the shell runs unconfined with a notice,
/// the same posture Windows has — Debian 12 ships 6.1 and RHEL 9 ships 5.14, so
/// the band is narrow, but the notice must say so plainly.
pub(super) fn detect_backend_uncached() -> OsSandboxBackend {
    if landlock_available() {
        OsSandboxBackend::Landlock
    } else {
        OsSandboxBackend::None
    }
}

/// Whether this kernel has the Landlock LSM enabled — the authoritative answer
/// being the list of active LSMs, not a probe.
fn landlock_available() -> bool {
    std::fs::read_to_string("/sys/kernel/security/lsm")
        .unwrap_or_default()
        .contains("landlock")
}

/// The GPU/compute device nodes present on this host, for the sandbox to bind
/// through.
///
/// A GPU node is opened **read-write** to submit work at all, so a ruleset that
/// grants only read access leaves the card unusable — and the failure names a
/// missing device rather than a sandbox, which reads as "this machine has no GPU"
/// and sends the agent off to work around a problem it does not have. A ROCm
/// build dies on `/dev/kfd`, a CUDA one on `/dev/nvidiactl`.
///
/// Matched by name rather than a fixed list because the numbered nodes
/// (`nvidia0`, `nvidia1`, …) depend on how many cards are installed. Read live:
/// a readdir of `/dev` costs microseconds, and a cached answer that missed a
/// device after a driver reload would be a worse bug than the cost it saved.
fn gpu_device_nodes() -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir("/dev") else {
        return Vec::new();
    };
    let mut out: Vec<std::path::PathBuf> = entries
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            // `kfd` is AMD's compute node; `dri` the render/card directory every
            // vendor uses; `nvidia*` covers `nvidiactl`, `nvidia-uvm`,
            // `nvidia-caps` and the per-card numbers.
            name == "kfd" || name == "dri" || name.starts_with("nvidia")
        })
        .map(|e| e.path())
        .collect();
    // Stable order so the argv a test asserts on does not depend on readdir.
    out.sort();
    out
}

/// The Landlock fallback: the shell is spawned exactly as it would be
/// unsandboxed, but the child confines *itself* between fork and exec, so the
/// ruleset covers the shell and every descendant it goes on to spawn.
///
/// One limit, decided and noticed: reads are unrestricted, because Landlock's
/// read axis cannot express "everything except…" without enumerating the
/// filesystem. That costs `Read` nothing (no writable roots IS the whole mode)
/// and costs `Strict` its read confinement for shell children, which
/// [`STRICT_DEGRADES_UNDER_LANDLOCK_NOTICE`] admits. A blocked write surfaces as
/// EACCES rather than EROFS.
///
/// In `Read` mode the policy's writable roots are empty, which is exactly
/// right here: the child may then write nowhere at all but `/dev/null`.
pub(super) fn landlock_command(
    shell: crate::Shell,
    cmd_str: &str,
    policy: &SandboxPolicy,
    notices: &SandboxNotices,
) -> tokio::process::Command {
    let mut cmd = shell.command(cmd_str);
    // Open and check every root *before* the fork: a missing path fails the
    // ruleset, the descriptor is what the rule is built from (so a swapped root
    // cannot redirect it), and the child must not touch the allocator post-fork.
    let mut writable: Vec<PathFd> = Vec::new();
    for root in &policy.writable_roots {
        match open_root_checked(root) {
            Ok(fd) => writable.push(fd),
            Err(why) => {
                notices.set(format!(
                    "sandbox: writable root {} left out: {why}",
                    root.display()
                ));
            }
        }
    }
    // SAFETY: the closure runs in the forked child before `exec`. It issues
    // landlock/prctl syscalls and builds the ruleset from data moved in
    // beforehand; it shares no lock, handle, or global with the parent, and it
    // never spawns a thread.
    unsafe {
        cmd.pre_exec(move || install_landlock_rules(&writable));
    }
    cmd
}

/// Open `root` once and confirm `/proc/self/fd/<fd>` reports the canonical path
/// the policy names; a swapped root is refused and left out of the ruleset.
fn open_root_checked(root: &Path) -> std::io::Result<PathFd> {
    let fd = PathFd::new(root).map_err(std::io::Error::other)?;
    let link = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_fd().as_raw_fd()))?;
    if link != root {
        return Err(std::io::Error::other(format!(
            "it now resolves to {} instead of {}",
            link.display(),
            root.display()
        )));
    }
    Ok(fd)
}

/// Codex's `install_filesystem_landlock_rules_on_current_thread`
/// (`linux-sandbox/src/landlock.rs`) minus its seccomp: read everything, write
/// only `/dev/null` and the writable roots.
///
/// `BestEffort` compatibility means an older kernel silently enforces the
/// subset of ABI v5 it understands — but a kernel that enforces *nothing*
/// fails the spawn rather than running the command unconfined.
///
/// **No network handling at all**, deliberately: the sandbox confines the
/// filesystem and nothing else. `AccessNet` reached only TCP `bind`/`connect`
/// (ABI v4 added exactly two network rights and v5 adds none), so UDP — DNS and
/// QUIC/HTTP3 with it — raw sockets and anything already connected were outside
/// what it could express. A boundary that partial was a vestigial field rather
/// than a feature; if network confinement returns it needs a real threat model.
fn install_landlock_rules(writable_roots: &[PathFd]) -> std::io::Result<()> {
    use landlock::{
        ABI, Access, AccessFs, CompatLevel, Compatible, Ruleset, RulesetAttr, RulesetCreatedAttr,
        RulesetStatus, path_beneath_rules,
    };

    let abi = ABI::V5;
    let access_rw = AccessFs::from_all(abi);
    let access_ro = AccessFs::from_read(abi);

    let base = Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(access_rw)
        .map_err(std::io::Error::other)?;

    let mut ruleset = base
        .create()
        .map_err(std::io::Error::other)?
        .add_rules(path_beneath_rules(["/"], access_ro))
        .map_err(std::io::Error::other)?
        .add_rules(path_beneath_rules(["/dev/null"], access_rw))
        .map_err(std::io::Error::other)?
        // A GPU node is opened read-write to submit work at all, so read access
        // alone leaves it unusable: the nodes are visible, but the ruleset would
        // otherwise deny the open. See `gpu_device_nodes`.
        .add_rules(path_beneath_rules(gpu_device_nodes(), access_rw))
        .map_err(std::io::Error::other)?
        // Codex calls this `set_no_new_privs`, deprecated since its pin.
        .no_new_privs(true);

    if !writable_roots.is_empty() {
        ruleset =
            ruleset
                .add_rules(writable_roots.iter().map(|fd| {
                    Ok::<_, landlock::RulesetError>(PathBeneath::new(fd.as_fd(), access_rw))
                }))
                .map_err(std::io::Error::other)?;
    }
    let status = ruleset.restrict_self().map_err(std::io::Error::other)?;
    if status.ruleset == RulesetStatus::NotEnforced {
        // Half-confined is not confined: refuse the spawn instead.
        return Err(std::io::Error::other("landlock not enforced"));
    }
    Ok(())
}
