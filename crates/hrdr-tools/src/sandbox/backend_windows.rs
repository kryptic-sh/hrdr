//! The Windows backend: a re-exec of hrdr that lowers itself to Low integrity.
//! The wrapper's argv is built on every platform, so its tests run off Windows.

#[cfg(windows)]
use super::OsSandboxBackend;

/// Windows: Mandatory Integrity Control, which every supported release has.
///
/// The only precondition is being able to name our own executable to re-exec —
/// the confinement is applied by a child of ours that lowers its own token (see
/// [`low_integrity_args`]), so an unresolvable `current_exe` means no backend
/// rather than a backend that silently confines nothing.
#[cfg(windows)]
pub(super) fn detect_backend_uncached() -> OsSandboxBackend {
    match std::env::current_exe() {
        Ok(_) => OsSandboxBackend::LowIntegrity,
        Err(_) => OsSandboxBackend::None,
    }
}

/// The hidden `argv[1]` that puts hrdr into its own confinement wrapper.
///
/// Windows has no `pre_exec`, and a `tokio::process::Command` cannot carry a
/// custom token, so there is nowhere in the spawn seam to hand the kernel a
/// lowered token. Re-execing ourselves is what closes that gap: the wrapper
/// lowers ITS token — permitted, because only raising integrity is refused —
/// and every descendant inherits the result. Same shape as `sandbox-exec -p
/// <profile> -- <shell> -c <cmd>`, with hrdr playing `sandbox-exec`.
///
/// Double-underscored and undocumented: it is an implementation detail of the
/// Windows backend, not a command anyone should type.
pub const SANDBOX_EXEC_ARG: &str = "__sandbox-exec";

/// The full argv for the Low-integrity wrapper: `__sandbox-exec
/// --unix-style-paths <bool> -- <shell> <invocation args>`, passed to our
/// executable. The invocation's environment goes on the wrapper's own `Command`
/// ([`crate::tools::shell::ShellInvocation::set_env`]) and reaches the shell by
/// inheritance, so the wrapper passes on a command it never parses.
///
/// No writable roots are threaded through here: `Read` relies on its writable
/// root sitting under `%USERPROFILE%\AppData\LocalLow` (already Low-labelled by
/// Windows), so a Low-integrity child can write that directory and nothing
/// labelled Medium (`Jail` holds no shell at all). `Write` still needs its roots
/// labelled Low before a confined child could write to them, which is a
/// filesystem mutation and a separate slice — until then `Write` keeps the
/// software path-guard and the no-OS-sandbox notice, exactly as it did before
/// this backend existed.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn low_integrity_args(
    shell: crate::Shell,
    invocation: &crate::tools::shell::ShellInvocation,
    unix_style_paths: bool,
) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec![
        SANDBOX_EXEC_ARG.into(),
        "--unix-style-paths".into(),
        unix_style_paths.to_string().into(),
        "--".into(),
        shell.executable().into(),
    ];
    args.extend(invocation.args.iter().map(std::ffi::OsString::from));
    args
}

/// Lower this process's token to Low integrity, permanently and irreversibly.
///
/// Called by the [`SANDBOX_EXEC_ARG`] wrapper on itself before it spawns the
/// real shell. After this returns, the kernel refuses every write to an object
/// labelled Medium or higher; reads are unaffected.
///
/// # Errors
///
/// Any failure must be fatal to the caller: a wrapper that could not lower
/// itself and ran the command anyway would execute it unconfined while the
/// backend reported as active, which is worse than having no backend.
#[cfg(windows)]
pub fn lower_current_process_to_low_integrity() -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::{
        CloseHandle,
        HANDLE,
    };
    use windows_sys::Win32::Security::{
        SID_AND_ATTRIBUTES,
        SetTokenInformation,
        TOKEN_ADJUST_DEFAULT,
        TOKEN_MANDATORY_LABEL,
        TokenIntegrityLevel,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess,
        OpenProcessToken,
    };

    /// `SE_GROUP_INTEGRITY`, spelled out for the same reason the SID below is:
    /// `windows-sys` 0.52 does not export it from `Win32::Security`, and which
    /// module a constant lives in has moved between releases. The value is fixed
    /// by the ABI — it marks the SID in a `TOKEN_MANDATORY_LABEL` as the token's
    /// integrity label rather than an ordinary group.
    const SE_GROUP_INTEGRITY: u32 = 0x0000_0020;

    // S-1-16-4096 built inline rather than via `ConvertStringSidToSidW`: that
    // returns a `LocalFree`-owned allocation, and both the handle type and the
    // module `LocalFree` lives in have moved between `windows-sys` releases. A
    // literal SID needs no allocator and no second feature, and its layout is
    // fixed by the SID format: revision, sub-authority count, the six-byte
    // authority (SECURITY_MANDATORY_LABEL_AUTHORITY), then one little-endian
    // sub-authority (SECURITY_MANDATORY_LOW_RID = 0x1000).
    #[repr(C, align(4))]
    struct LowIntegritySid([u8; 12]);
    let mut low_sid = LowIntegritySid([1, 1, 0, 0, 0, 0, 0, 16, 0x00, 0x10, 0x00, 0x00]);

    // SAFETY: `low_sid` is a stack local of exactly the SID layout the call
    // expects and outlives the call; `token` is checked before use and closed on
    // every path. Nothing here allocates, so there is nothing to leak.
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_DEFAULT, &mut token) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut label = TOKEN_MANDATORY_LABEL {
            Label: SID_AND_ATTRIBUTES {
                Sid: std::ptr::addr_of_mut!(low_sid).cast(),
                Attributes: SE_GROUP_INTEGRITY,
            },
        };
        let ok = SetTokenInformation(
            token,
            TokenIntegrityLevel,
            std::ptr::addr_of_mut!(label).cast(),
            (std::mem::size_of::<TOKEN_MANDATORY_LABEL>() + std::mem::size_of::<LowIntegritySid>())
                as u32,
        );
        let err = (ok == 0).then(std::io::Error::last_os_error);
        CloseHandle(token);
        match err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}
