//! The Windows `__sandbox-exec` wrapper: run a command at Low integrity.

use anyhow::{
    Context as _,
    Result,
};

/// The Windows sandbox wrapper: `hrdr __sandbox-exec -- <program> <args…>`.
///
/// Lowers this process to Low integrity and runs the rest of the argv, so every
/// descendant inherits the confinement. Intercepted before `Cli::parse` because
/// it is not a user-facing command and clap must never see it.
///
/// Returns `None` when this is an ordinary invocation. Any failure to confine is
/// fatal: running the command unconfined while the backend reports itself active
/// is the one outcome worse than having no backend at all.
pub(super) fn run_sandbox_exec_wrapper() -> Option<Result<i32>> {
    let mut argv = std::env::args_os().skip(1);
    if argv.next()? != hrdr_tools::sandbox::SANDBOX_EXEC_ARG {
        return None;
    }
    Some((|| {
        let mut next = argv.next();
        let mut unix_style_paths = true;
        if next.as_deref() == Some(std::ffi::OsStr::new("--unix-style-paths")) {
            unix_style_paths = match argv.next().as_deref().and_then(|value| value.to_str()) {
                Some("true") => true,
                Some("false") => false,
                _ => anyhow::bail!("__sandbox-exec: --unix-style-paths requires `true` or `false`"),
            };
            next = argv.next();
        }
        anyhow::ensure!(
            next.as_deref() == Some(std::ffi::OsStr::new("--")),
            "__sandbox-exec: expected `--` before program"
        );
        let program = argv
            .next()
            .context("__sandbox-exec: no program after `--`")?;
        hrdr_tools::sandbox::lower_current_process_to_low_integrity()
            .context("__sandbox-exec: could not lower this process to Low integrity")?;
        let status = std::process::Command::new(&program)
            .args(argv)
            .status()
            .with_context(|| {
                format!(
                    "__sandbox-exec: spawning {}",
                    hrdr_tools::display_path(std::path::Path::new(&program), unix_style_paths)
                )
            })?;
        // Propagate the child's code, whole, so the caller's exit-status handling
        // is unchanged by the extra process in between: `cargo test`'s 101 and
        // grep's 2 mean something, and Windows codes do not fit in a `u8`.
        Ok(status.code().unwrap_or(1))
    })())
}
