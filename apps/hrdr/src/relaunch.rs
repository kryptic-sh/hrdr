//! Relaunch: the `main.rs` half of a rebirth — resolve the binary to run,
//! rebuild argv without the TUI startup command, and exec in place on Unix.

use std::ffi::{
    OsStr,
    OsString,
};
use std::path::{
    Path,
    PathBuf,
};

/// The program name looked up on `PATH` when the running binary's own path is
/// gone — the Linux deleted-inode case after `cargo install` replaces a running
/// binary.
const RELAUNCH_PROGRAM: &str = "hrdr";

/// The resolved relaunch: the binary to execute, its argv without the program
/// name and the dropped TUI startup command, and the session id the new process
/// resumes through `HRDR_REBIRTH_SESSION`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RelaunchPlan {
    program: PathBuf,
    args: Vec<OsString>,
    session_id: String,
}

/// Resolve the binary to relaunch: the running binary's own path when it still
/// exists, otherwise `hrdr` found on `PATH` (the Linux deleted-inode case after
/// `cargo install` replaces a running binary).
///
/// Known limit: when the running binary is a different install from the one
/// `cargo install` updated (for example running `target/release/hrdr` while
/// `~/.cargo/bin/hrdr` is replaced), `current_exe()` still exists and the old
/// build is relaunched; the new process's rebirth notice prints the binary path
/// and version it actually runs, so a stale binary is visible rather than
/// silent.
fn resolve_relaunch_binary(
    current_exe: Option<&Path>,
    exists: impl FnOnce(&Path) -> bool,
    find_on_path: impl FnOnce(&str) -> Option<OsString>,
) -> Result<PathBuf, String> {
    if let Some(path) = current_exe
        && exists(path)
    {
        return Ok(path.to_path_buf());
    }
    if let Some(found) = find_on_path(RELAUNCH_PROGRAM) {
        return Ok(PathBuf::from(found));
    }
    let running = current_exe.map_or_else(
        || "the running executable's path is unknown".to_string(),
        |path| format!("{} no longer exists", path.display()),
    );
    Err(format!(
        "cannot relaunch: {running} and `{RELAUNCH_PROGRAM}` was not found on PATH"
    ))
}

/// The binary to relaunch this process as, resolved against the real process:
/// its own `current_exe()` when that path still exists, else `hrdr` on `PATH`.
fn relaunch_program() -> Result<PathBuf, String> {
    let current_exe = std::env::current_exe().ok();
    resolve_relaunch_binary(
        current_exe.as_deref(),
        |path| path.is_file(),
        |program| hrdr_tools::find_program(program, None),
    )
}

/// Rebuild the argv a relaunch execs from the captured launch argv: drop the
/// program name and the trailing TUI startup-command words (the clap `input`
/// positional, whose `trailing_var_arg` claims every word from the first
/// positional on), plus the `--` separator that introduced them when it now
/// ends the line. Every other launch word — flags and their values — is
/// preserved verbatim. A launch command line that does not end with the words
/// clap parsed is refused rather than guessed at.
fn relaunch_args(argv: &[OsString], input: &[String]) -> Result<Vec<OsString>, String> {
    let args = argv.get(1..).unwrap_or_default();
    let keep = args.len().checked_sub(input.len()).ok_or_else(|| {
        format!(
            "the launch command line ({} words) is shorter than its startup command",
            args.len()
        )
    })?;
    let (flags, dropped) = args.split_at(keep);
    let drops_input = dropped.len() == input.len()
        && dropped
            .iter()
            .zip(input)
            .all(|(word, expected)| word.as_os_str() == OsStr::new(expected.as_str()));
    if !drops_input {
        return Err(
            "the launch command line does not end with the TUI startup command clap parsed"
                .to_string(),
        );
    }
    let mut rebuilt = flags.to_vec();
    if rebuilt
        .last()
        .is_some_and(|word| word.as_os_str() == OsStr::new("--"))
    {
        rebuilt.pop();
    }
    Ok(rebuilt)
}

/// Resolve a rebirth relaunch into a [`RelaunchPlan`]: refuse a platform with
/// no exec implementation, require a session id to resume, resolve the binary
/// and rebuild argv without the TUI startup command. Nothing is executed here.
fn prepare_relaunch(
    rebirth: &hrdr_tui::RebirthPlan,
    argv: &[OsString],
    startup_words: &[String],
) -> Result<RelaunchPlan, String> {
    if let Some(reason) = hrdr_tui::rebirth_platform_refusal() {
        return Err(reason.to_string());
    }
    let session_id = rebirth.session_id.trim();
    if session_id.is_empty() {
        return Err("rebirth failed — the session to resume has no id".to_string());
    }
    let program = relaunch_program()
        .map_err(|reason| format!("rebirth failed — {reason}; session '{session_id}' is saved"))?;
    let args = relaunch_args(argv, startup_words)
        .map_err(|reason| format!("rebirth failed — {reason}; session '{session_id}' is saved"))?;
    Ok(RelaunchPlan {
        program,
        args,
        session_id: session_id.to_string(),
    })
}

/// The `Command` a relaunch execs: the resolved binary, the rebuilt argv, and
/// the session id to resume. Environment, working directory and stdio stay
/// inherited — the process environment already had `HRDR_REBIRTH_SESSION`
/// stripped at startup, so the child receives only the explicit target.
#[cfg(unix)]
fn relaunch_command(plan: &RelaunchPlan) -> std::process::Command {
    let mut command = std::process::Command::new(&plan.program);
    command
        .args(&plan.args)
        .env(crate::REBIRTH_SESSION_ENV, &plan.session_id);
    command
}

/// Replace this process with the relaunch plan's binary (Unix only).
///
/// `exec` keeps the PID, so the shell waits for the new hrdr and the terminal
/// the TUI restored is reused. Returns only on failure: the message to report,
/// never a silent success.
#[cfg(unix)]
fn exec_relaunch(plan: &RelaunchPlan) -> String {
    use std::os::unix::process::CommandExt;

    let error = relaunch_command(plan).exec();
    format!(
        "rebirth failed — could not execute {}: {error}; session '{}' is saved",
        plan.program.display(),
        plan.session_id
    )
}

/// Non-Unix platforms have no exec implementation; [`prepare_relaunch`] refuses
/// them (through `hrdr_tui::rebirth_platform_refusal`) before this point, and
/// this arm never reports a restart that did not happen.
#[cfg(not(unix))]
fn exec_relaunch(plan: &RelaunchPlan) -> String {
    let reason = hrdr_tui::rebirth_platform_refusal().unwrap_or("no process exec support");
    format!(
        "rebirth failed — {reason}; session '{}' is saved",
        plan.session_id
    )
}

/// Resolve and perform the relaunch after a rebirth saved the session. Returns
/// only on failure, with the message to report; on Unix a successful `exec`
/// never returns.
pub(super) fn relaunch(
    rebirth: &hrdr_tui::RebirthPlan,
    argv: &[OsString],
    startup_words: &[String],
) -> String {
    match prepare_relaunch(rebirth, argv, startup_words) {
        Ok(plan) => exec_relaunch(&plan),
        Err(error) => error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    use crate::cli::Cli;

    /// Build an argv-like vector from literal words for the relaunch tests.
    fn os(words: &[&str]) -> Vec<OsString> {
        words.iter().map(|word| OsString::from(*word)).collect()
    }

    #[test]
    fn relaunch_keeps_the_running_binary_when_its_path_still_exists() {
        let current = Path::new("/opt/hrdr/bin/hrdr");
        let program = resolve_relaunch_binary(
            Some(current),
            |path| {
                assert_eq!(path, current);
                true
            },
            |_| panic!("PATH must not be consulted while current_exe still exists"),
        )
        .expect("the existing current_exe resolves");
        assert_eq!(program, current);
    }

    #[test]
    fn a_replaced_or_deleted_binary_falls_back_to_hrdr_on_path() {
        let program = resolve_relaunch_binary(
            Some(Path::new("/tmp/gone/hrdr")),
            |_| false,
            |name| {
                assert_eq!(name, RELAUNCH_PROGRAM);
                Some(OsString::from("/home/user/.cargo/bin/hrdr"))
            },
        )
        .expect("PATH supplies hrdr when current_exe is gone");
        assert_eq!(program, PathBuf::from("/home/user/.cargo/bin/hrdr"));
    }

    #[test]
    fn missing_current_exe_and_missing_path_hrdr_fail_clearly() {
        let error =
            resolve_relaunch_binary(None, |_| false, |_| None).expect_err("no binary to relaunch");
        assert!(error.contains("cannot relaunch"), "{error}");
        assert!(error.contains("unknown"), "{error}");
        assert!(error.contains(RELAUNCH_PROGRAM), "{error}");
        assert!(error.contains("PATH"), "{error}");

        let error = resolve_relaunch_binary(Some(Path::new("/tmp/gone/hrdr")), |_| false, |_| None)
            .expect_err("no binary to relaunch");
        assert!(error.contains("cannot relaunch"), "{error}");
        assert!(error.contains("/tmp/gone/hrdr"), "{error}");
        assert!(error.contains("no longer exists"), "{error}");
        assert!(error.contains("PATH"), "{error}");
    }

    #[test]
    fn relaunch_args_drop_the_tui_startup_command_and_keep_flags() {
        let argv = os(&[
            "hrdr",
            "--model",
            "zen://kimi-k2",
            "--trust",
            "/model",
            "gpt-5",
        ]);
        let cli = Cli::parse_from(&argv);
        assert_eq!(cli.input, vec!["/model", "gpt-5"]);
        let rebuilt = relaunch_args(&argv, &cli.input).expect("the tail is the startup command");
        assert_eq!(rebuilt, os(&["--model", "zen://kimi-k2", "--trust"]));

        // The rebuilt line parses to the same flags with no startup command.
        let mut relaunched = os(&["hrdr"]);
        relaunched.extend(rebuilt);
        let parsed = Cli::parse_from(&relaunched);
        assert_eq!(parsed.model.as_deref(), Some("zen://kimi-k2"));
        assert!(parsed.trust);
        assert!(parsed.input.is_empty());
    }

    #[test]
    fn relaunch_args_handle_the_double_dash_and_keep_every_other_word() {
        let cases: [(&[&str], &[&str], &[&str]); 4] = [
            (&["hrdr", "--", "/new"], &["/new"], &[]),
            (
                &["hrdr", "--model", "m", "--", "/new", "x"],
                &["/new", "x"],
                &["--model", "m"],
            ),
            (
                &["hrdr", "--", "/new", "--", "x"],
                &["/new", "--", "x"],
                &[],
            ),
            (&["hrdr", "--trust", "--vim"], &[], &["--trust", "--vim"]),
        ];
        for (argv, input, want) in cases {
            let argv = os(argv);
            let cli = Cli::parse_from(&argv);
            assert_eq!(cli.input, input, "{argv:?}");
            let rebuilt =
                relaunch_args(&argv, &cli.input).expect("the tail is the startup command");
            assert_eq!(rebuilt, os(want), "{argv:?}");
        }
    }

    #[test]
    fn relaunch_args_refuse_an_argv_that_does_not_match_the_startup_command() {
        let argv = os(&["hrdr", "--model", "m", "/new"]);
        let error = relaunch_args(&argv, &["/other".to_string()])
            .expect_err("a tail that is not the startup command is refused");
        assert!(error.contains("startup command"), "{error}");

        let error = relaunch_args(&os(&["hrdr"]), &["/new".to_string()])
            .expect_err("more startup words than argv words is refused");
        assert!(error.contains("shorter"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn relaunch_command_sets_the_rebirth_session_env_on_the_child() {
        use crate::REBIRTH_SESSION_ENV;

        let plan = RelaunchPlan {
            program: PathBuf::from("/opt/hrdr/bin/hrdr"),
            args: os(&["--model", "zen://kimi-k2", "--vim"]),
            session_id: "session-42".to_string(),
        };
        let command = relaunch_command(&plan);
        assert_eq!(command.get_program(), OsStr::new("/opt/hrdr/bin/hrdr"));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            vec![
                OsStr::new("--model"),
                OsStr::new("zen://kimi-k2"),
                OsStr::new("--vim"),
            ]
        );
        assert_eq!(
            command.get_envs().collect::<Vec<_>>(),
            vec![(
                OsStr::new(REBIRTH_SESSION_ENV),
                Some(OsStr::new("session-42")),
            )],
            "only the rebirth target is set; the rest of the environment is inherited"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_relaunch_is_not_refused_as_unsupported() {
        assert_eq!(hrdr_tui::rebirth_platform_refusal(), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_relaunch_refuses_with_the_unsupported_message() {
        let reason = hrdr_tui::rebirth_platform_refusal().expect("Windows must refuse rebirth");
        assert!(
            reason.contains("Windows") && reason.contains("not supported"),
            "the refusal names Windows as unsupported: {reason}"
        );
    }

    #[cfg(all(not(unix), not(windows)))]
    #[test]
    fn other_platforms_refuse_relaunch_with_the_unsupported_message() {
        let reason = hrdr_tui::rebirth_platform_refusal().expect("non-Unix must refuse rebirth");
        assert!(
            reason.contains("not supported"),
            "the refusal says the platform is unsupported: {reason}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn prepare_relaunch_refuses_an_empty_session_id() {
        let rebirth = hrdr_tui::RebirthPlan {
            session_id: "   ".to_string(),
            note: "continue".to_string(),
        };
        let error = prepare_relaunch(&rebirth, &os(&["hrdr"]), &[])
            .expect_err("a blank session id cannot be resumed");
        assert!(error.contains("no id"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn prepare_relaunch_wires_the_resolved_binary_args_and_session() {
        let rebirth = hrdr_tui::RebirthPlan {
            session_id: "  session-7 ".to_string(),
            note: "keep going".to_string(),
        };
        let argv = os(&["hrdr", "--vim", "/model", "gpt-5"]);
        let cli = Cli::parse_from(&argv);
        let plan = prepare_relaunch(&rebirth, &argv, &cli.input).expect("a unix relaunch resolves");
        assert_eq!(plan.program, std::env::current_exe().unwrap());
        assert_eq!(plan.args, os(&["--vim"]));
        assert_eq!(plan.session_id, "session-7");
    }
}
