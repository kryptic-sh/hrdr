//! The note that names the sandbox as the likely cause of a refused write.

use super::{
    SandboxMode,
    SandboxPolicy,
    join_paths,
};

/// What a write refused on Windows prints, in `cmd` (`Access is denied.`) and in
/// PowerShell (`Access to the path '…' is denied.`) — captured from a
/// Low-integrity process, and identical to an ordinary ACL refusal. Takes the
/// lowercased output.
pub(super) fn is_access_denied(lower: &str) -> bool {
    lower.contains("access is denied")
        || (lower.contains("access to the path") && lower.contains("is denied"))
}

/// The hedged note for a refused write in Windows read-only mode — see
/// [`sandbox_denial_note`].
const WINDOWS_READ_DENIAL_NOTE: &str = "\n\n[sandbox] this \"access denied\" may be hrdr's \
     sandbox: in read-only mode on Windows, commands run at Low integrity and can write only \
     inside hrdr's private LocalLow cache and temp directory (`$npm_config_cache` and \
     `$TMPDIR`, when granted) — though an ordinary permission error prints the same words. If \
     the write is genuinely needed, say so: the user can run the command themselves with \
     `!<command>`. Do not report the tool as missing or broken.";

/// The note alone — the only thing any caller wants, now that there is exactly one
/// kind of denial to report.
///
/// There used to be a `DenialKind` beside it, so `shell` could decide what to *do*
/// about a failure: offer to re-run the command outside the sandbox, or not. With
/// escalation gone there is nothing to decide, and the network and ssh kinds went
/// with the confinements that caused them. Explaining the failure is the whole job.
pub fn sandbox_denial_note(
    policy: &SandboxPolicy,
    output: &str,
    unix_style_paths: bool,
) -> Option<String> {
    if policy.mode == SandboxMode::None {
        return None;
    }
    let lower = output.to_ascii_lowercase();
    // Windows confines read-only mode by running commands at Low integrity, and
    // a write refused that way prints exactly what an ordinary ACL refusal does.
    // So the note can only say it MAY be the sandbox — the owner's call, over
    // saying nothing and letting the agent report a working tool as broken.
    if cfg!(windows) && policy.mode == SandboxMode::Read && is_access_denied(&lower) {
        return Some(WINDOWS_READ_DENIAL_NOTE.to_string());
    }
    if !lower.contains("read-only file system") && !lower.contains("erofs") {
        return None;
    }
    let (where_writable, runner_hint) = if policy.mode == SandboxMode::Read {
        match policy.cache_roots.first() {
            Some(root) => (
                format!(
                    "in read-only mode writes are refused everywhere except this agent's private \
                     cache and temp directory: {}",
                    crate::display_path(root, unix_style_paths)
                ),
                "Point package runners at `$npm_config_cache` (already set for `npm`/`npx`) and \
                 throwaway files at `$TMPDIR` — or run a copy already on PATH.",
            ),
            None => (
                "nothing is writable for this agent (read-only mode)".to_string(),
                "If it was a package runner fetching a tool (`npx`, `uvx`, `pipx`), run the copy \
                 already on PATH instead of downloading one.",
            ),
        }
    } else if policy.writable_roots.is_empty() {
        (
            "nothing is writable for this agent".to_string(),
            "If it was a package runner fetching a tool (`npx`, `uvx`, `pipx`), run the copy \
             already on PATH instead of downloading one.",
        )
    } else {
        (
            format!(
                "writable here: {}{}",
                join_paths(policy.project_writable_roots(), unix_style_paths),
                policy.cache_roots_clause(),
            ),
            "If it was a package runner fetching a tool (`npx`, `uvx`, `pipx`), run the copy \
             already on PATH instead of downloading one.",
        )
    };
    Some(format!(
        "\n\n[sandbox] the \"read-only file system\" above is hrdr's sandbox refusing a write \
         outside this agent's roots — {where_writable}. The program is installed and working; it \
         tried to write somewhere it may not. {runner_hint} If the write is \
         genuinely needed, say so and name the directory — the user can allow it with \
         `sandbox_writable_roots` in the config or `--sandbox-writable-root <PATH>` on the \
         command line, and they can run the command themselves with `!<command>` — but do not \
         report the tool as missing or broken."
    ))
}
