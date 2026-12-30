//! Directory-trust gate for `hrdr`: whether `cwd`'s files may steer this session.

use super::{
    Cli,
    Command,
};

/// What the trust check decided for this session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TrustGate {
    /// The directory is trusted — in the store, or for this process by
    /// `--trust`/`--trust-always`: start normally.
    Proceed,
    /// Not trusted: start jailed — read the tree, run nothing out of it.
    Jail,
    /// The user cancelled. Start nothing.
    Stop,
    /// `hrdr run` in an untrusted directory with no trust flag and no explicit
    /// `jail` sandbox: refuse with this message before the run starts.
    Refuse(String),
}

/// Which command is asking the trust gate, which decides what an untrusted
/// directory does when nobody is at the keyboard.
#[derive(Debug, Clone, Copy)]
pub(crate) enum TrustGateMode<'a> {
    /// Bare `hrdr`: ask the user. Whether the session is jailed is computed from
    /// these inputs only when the question is actually asked, so a trusted
    /// folder runs no profile discovery for it.
    Tui {
        config: &'a hrdr_agent::AgentConfig,
        agent: Option<&'a str>,
        sandbox_flag: Option<hrdr_tools::SandboxMode>,
    },
    /// `hrdr run`: refuse unless the session sandbox was explicitly `jail`.
    Run { explicit_jail: bool },
    /// `hrdr models`: runs no agent, so it returns `Jail` (nothing runs, and
    /// the untrusted directory contributes no agent files).
    Models,
    /// `hrdr mcp`: checks trust per session's working directory at tool-call
    /// time instead of asking or refusing up front; the process cwd only takes
    /// the `--trust`/`--trust-always` flags.
    Mcp,
    /// `hrdr acp`: checks trust per session's working directory at `session/new`
    /// instead of asking or refusing up front.
    Acp,
    /// `hrdr __session serve`: one detached owner built by `hrdr mcp`; trust is
    /// decided per session by the frontend that spawned it.
    Session,
}

/// The trust mode for a command, and the inputs to compute a bare `hrdr`
/// session's jail answer from when its trust question is asked.
pub(crate) fn trust_gate_mode<'a>(
    command: Option<&'a Command>,
    explicit_jail: bool,
    config: &'a hrdr_agent::AgentConfig,
    agent: Option<&'a str>,
    sandbox_flag: Option<hrdr_tools::SandboxMode>,
) -> TrustGateMode<'a> {
    match command {
        Some(Command::Run { .. }) => TrustGateMode::Run { explicit_jail },
        Some(Command::Models) => TrustGateMode::Models,
        Some(Command::Mcp { .. }) => TrustGateMode::Mcp,
        Some(Command::Acp) => TrustGateMode::Acp,
        Some(Command::Session(_)) => TrustGateMode::Session,
        Some(Command::Hub(_)) | Some(Command::Peer(_)) | Some(Command::AcpMcpProxy) => {
            unreachable!("handled before provider setup")
        }
        None => TrustGateMode::Tui {
            config,
            agent,
            sandbox_flag,
        },
    }
}

/// The trust mode for a parsed CLI: the call-site argument assembly for
/// [`trust_gate_mode`], carrying the `--agent` flag into the TUI question.
pub(crate) fn trust_gate_mode_for_cli<'a>(
    cli: &'a Cli,
    explicit_jail: bool,
    config: &'a hrdr_agent::AgentConfig,
    sandbox_flag: Option<hrdr_tools::SandboxMode>,
) -> TrustGateMode<'a> {
    trust_gate_mode(
        cli.command.as_ref(),
        explicit_jail,
        config,
        cli.agent.as_deref(),
        sandbox_flag,
    )
}

/// What the CLI asked the trust gate to do for this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrustFlag {
    /// No trust flag: the store and the mode decide.
    None,
    /// `--trust`: trust the working directory for this process, write nothing.
    Once,
    /// `--trust-always`: trust it for this process and record it in the store.
    Always,
}

/// Refuse `--trust`/`--trust-always` uses clap's per-level conflict check cannot
/// see: both flags at different subcommand levels (clap checks each level, then
/// propagates globals), and either flag on `hrdr hub` / `hrdr __peer` /
/// `hrdr __acp-mcp-proxy`, which run no session and would ignore it. Returns a
/// clap usage error so the caller exits 2 with clap's own rendering.
pub(crate) fn trust_flag_usage_error(cli: &Cli) -> Option<clap::Error> {
    use clap::CommandFactory;

    let flag = if cli.trust {
        "--trust"
    } else {
        "--trust-always"
    };
    let message = if cli.trust && cli.trust_always {
        "the argument '--trust' cannot be used with '--trust-always'".to_string()
    } else if cli.trust || cli.trust_always {
        match &cli.command {
            Some(Command::Hub(_)) => {
                format!("the argument '{flag}' cannot be used with 'hrdr hub'")
            }
            Some(Command::Peer(_)) => {
                format!("the argument '{flag}' cannot be used with 'hrdr __peer'")
            }
            Some(Command::AcpMcpProxy) => {
                format!("the argument '{flag}' cannot be used with 'hrdr __acp-mcp-proxy'")
            }
            _ => return None,
        }
    } else {
        return None;
    };
    Some(Cli::command().error(clap::error::ErrorKind::ArgumentConflict, message))
}

/// Decide whether this working directory may steer the session, asking the user
/// the first time hrdr is opened in it.
///
/// A `--trust` or `--trust-always` flag trusts `cwd` for this process
/// (without asking, and `--trust` writes nothing); `--trust-always` also records
/// it through [`record_trust`], the same path the prompt's trusted answer uses.
///
/// Headless has nobody to answer. `hrdr models` runs no agent: it builds none,
/// and its notice says the directory is not trusted, so its agent files are not
/// read. `hrdr run` refuses an untrusted directory instead: a jailed run looked
/// like success (exit 0 after the model spent its steps on work the jail could
/// not do), and nobody is there to answer the prompt. The exception is an
/// explicit `jail` session sandbox, the documented way to audit code you do not
/// trust; the run proceeds jailed as before.
pub(crate) fn trust_gate(
    cwd: &std::path::Path,
    mode: TrustGateMode<'_>,
    flag: TrustFlag,
    ui: &hrdr_app::UiConfig,
    unix_style_paths: bool,
) -> TrustGate {
    trust_gate_with(
        cwd,
        mode,
        flag,
        hrdr_agent::trust::is_trusted(cwd),
        unix_style_paths,
        |c| hrdr_agent::trust::trust(c, unix_style_paths),
        |c, session_jail| ask_to_trust(c, ui, unix_style_paths, session_jail),
    )
}

/// Whether the TUI session whose trust question is about to be asked will
/// actually be jailed: the command-line sandbox flag if any (else config/env
/// `sandbox`) plus the `--agent` profile's declaration (built-in `prisoner`
/// always jailed) and the same precedence `main` applies. The question is asked
/// only for an untrusted directory, so project agent files are not part of the
/// resolution; a profile that exists only in the project is resolved after trust.
pub(crate) fn tui_session_jail(
    config: &hrdr_agent::AgentConfig,
    agent: Option<&str>,
    sandbox_flag: Option<hrdr_tools::SandboxMode>,
) -> bool {
    let baseline = sandbox_flag.unwrap_or(config.sandbox);
    let Some(agent) = agent else {
        return baseline == hrdr_tools::SandboxMode::Jail;
    };
    let mut probe = config.clone();
    probe.project_trusted = false;
    probe.sandbox = baseline;
    probe.session_sandbox = baseline;
    let Ok(profile) = hrdr_agent::resolve_main_agent_profile(&probe, agent) else {
        return baseline == hrdr_tools::SandboxMode::Jail;
    };
    if profile.keeps_builtin_jail() {
        return true;
    }
    hrdr_agent::session_sandbox_after_profile(baseline, profile.sandbox, sandbox_flag)
        == hrdr_tools::SandboxMode::Jail
}

/// The decision itself, with the store read, the recorder and the question
/// already supplied — so the table below is testable without moving this
/// process's XDG roots or finding a terminal to answer on.
fn trust_gate_with(
    cwd: &std::path::Path,
    mode: TrustGateMode<'_>,
    flag: TrustFlag,
    trusted: bool,
    unix_style_paths: bool,
    mut record: impl FnMut(&std::path::Path) -> anyhow::Result<()>,
    ask: impl FnOnce(&std::path::Path, bool) -> hrdr_agent::trust::TrustChoice,
) -> TrustGate {
    use hrdr_agent::trust;

    if trusted {
        // A trust flag in a directory already in the store still marks the
        // process answer, so later checks agree with it if the store changes
        // during the session.
        if matches!(flag, TrustFlag::Once | TrustFlag::Always) {
            trust::trust_for_process(cwd);
        }
        return TrustGate::Proceed;
    }
    match flag {
        TrustFlag::Once => {
            // `--trust` never records, so the process-scoped answer `/cwd` and
            // resume read has its one setting place here.
            trust::trust_for_process(cwd);
            return TrustGate::Proceed;
        }
        TrustFlag::Always => {
            record_trust(cwd, &mut record);
            return TrustGate::Proceed;
        }
        TrustFlag::None => {}
    }
    match mode {
        TrustGateMode::Tui {
            config,
            agent,
            sandbox_flag,
        } => {
            let session_jail = tui_session_jail(config, agent, sandbox_flag);
            match ask(cwd, session_jail) {
                trust::TrustChoice::Trusted => {
                    record_trust(cwd, &mut record);
                    TrustGate::Proceed
                }
                trust::TrustChoice::Untrusted => {
                    // The menu's screen is gone by now, so say what was chosen — a
                    // session that is quietly missing its shell reads as a bug.
                    eprintln!(
                        "hrdr: opening jailed — read-only tools, no shell, no project instructions."
                    );
                    TrustGate::Jail
                }
                trust::TrustChoice::Cancel => TrustGate::Stop,
            }
        }
        TrustGateMode::Models => {
            let notice = models_jail_notice(cwd, unix_style_paths);
            eprintln!("{notice}");
            TrustGate::Jail
        }
        TrustGateMode::Mcp | TrustGateMode::Acp | TrustGateMode::Session => TrustGate::Proceed,
        TrustGateMode::Run { explicit_jail } => {
            if explicit_jail {
                let notice = jail_notice(cwd, unix_style_paths);
                eprintln!("{notice}");
                TrustGate::Jail
            } else {
                let message = trust_refusal_message(cwd, unix_style_paths);
                eprintln!("hrdr: {message}");
                TrustGate::Refuse(message)
            }
        }
    }
}

/// Record `cwd` as trusted, shared by the prompt's trusted answer and
/// `--trust-always`. The answer holds for this process even if recording fails:
/// mark it for the process first, then record it, and on failure warn and
/// continue rather than downgrading the user's answer. The next start then
/// treats the directory as untrusted again — the TUI asks, `hrdr run` refuses,
/// `hrdr models` says its agent files are not read — because it was not
/// remembered.
fn record_trust(
    cwd: &std::path::Path,
    record: &mut impl FnMut(&std::path::Path) -> anyhow::Result<()>,
) {
    hrdr_agent::trust::trust_for_process(cwd);
    if let Err(e) = record(cwd) {
        eprintln!("hrdr: could not record this directory as trusted: {e:#}");
        eprintln!("hrdr: continuing for this session; it will not be remembered.");
    }
}

/// The headless jail notice: what an explicit `jail` run says when the
/// directory is not in the store.
fn jail_notice(cwd: &std::path::Path, unix_style_paths: bool) -> String {
    untrusted_jail_notice(
        cwd,
        unix_style_paths,
        "hrdr: --sandbox jail stays jailed whether or not this directory is trusted.",
    )
}

/// `hrdr models` runs no agent, so its notice says what is true of it: the
/// directory is not trusted, so its agent files are not read.
fn models_jail_notice(cwd: &std::path::Path, unix_style_paths: bool) -> String {
    format!(
        "hrdr: {} is not a trusted directory — its agent files are not read.\n\
         hrdr: hrdr models runs no agent; pass --trust or --trust-always to skip this notice, or open hrdr here interactively once to trust it.",
        hrdr_tools::display_path(cwd, unix_style_paths)
    )
}

fn untrusted_jail_notice(
    cwd: &std::path::Path,
    unix_style_paths: bool,
    second_line: &str,
) -> String {
    format!(
        "hrdr: {} is not a trusted directory — running in jail mode (read-only, no shell).\n{second_line}",
        hrdr_tools::display_path(cwd, unix_style_paths)
    )
}

/// The refusal body `hrdr run` carries as the `--json` error event's `message`
/// (no `hrdr: ` prefix, matching every other error event); stderr prints it
/// with that prefix.
fn trust_refusal_message(cwd: &std::path::Path, unix_style_paths: bool) -> String {
    format!(
        "{} is not a trusted directory — put every flag before the prompt: --trust for this run, --trust-always to remember it, or --sandbox jail to audit it read-only; or open hrdr here interactively once and trust it.",
        hrdr_tools::display_path(cwd, unix_style_paths)
    )
}

/// Put the question to the user, before the TUI starts.
///
/// The screen itself lives in `hrdr-tui`: it is drawn with ratatui so every
/// colour and attribute goes out through crossterm, which knows whether the
/// console can parse ANSI at all — a hand-written escape sequence does not, and
/// on a Windows console without VT processing it reaches the screen as literal
/// garbage. Drawing it there also shares the session's own theme and logo
/// animation rather than keeping a second copy that could drift, and it takes
/// the same `ui` config so the question is drawn in the resolved glyph set and
/// colour depth.
fn ask_to_trust(
    cwd: &std::path::Path,
    ui: &hrdr_app::UiConfig,
    unix_style_paths: bool,
    session_jail: bool,
) -> hrdr_agent::trust::TrustChoice {
    hrdr_tui::ask_trust(cwd, crate::LOGO_ART, ui, unix_style_paths, session_jail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use hrdr_agent::trust::TrustChoice;

    fn tui_mode() -> TrustGateMode<'static> {
        static CFG: std::sync::LazyLock<hrdr_agent::AgentConfig> =
            std::sync::LazyLock::new(hrdr_agent::AgentConfig::default);
        TrustGateMode::Tui {
            config: &CFG,
            agent: None,
            sandbox_flag: None,
        }
    }

    fn never_asked(_: &std::path::Path, _: bool) -> TrustChoice {
        panic!("this decision must not ask the user")
    }

    fn never_recorded(_: &std::path::Path) -> anyhow::Result<()> {
        panic!("this decision must not record the directory")
    }

    #[test]
    fn a_trusted_directory_is_never_asked_about() {
        let g = trust_gate_with(
            std::path::Path::new("/x"),
            tui_mode(),
            TrustFlag::None,
            true,
            true,
            never_recorded,
            never_asked,
        );
        assert!(matches!(g, TrustGate::Proceed));
    }

    /// A trusted directory with `--trust` still marks the process answer, so
    /// later checks agree if the store changes during the session.
    #[test]
    fn the_trust_flag_in_an_already_trusted_directory_marks_the_process() {
        for flag in [TrustFlag::Once, TrustFlag::Always] {
            let dir = tempfile::tempdir().unwrap();
            let g = trust_gate_with(
                dir.path(),
                tui_mode(),
                flag,
                true,
                true,
                never_recorded,
                never_asked,
            );
            assert!(matches!(g, TrustGate::Proceed), "{flag:?}");
            assert!(
                hrdr_agent::trust::is_trusted_for_process(dir.path()),
                "{flag:?}: the process answer is marked even when the store already trusts it"
            );
        }
    }

    /// Already in the store: `--trust-always` proceeds and leaves it unchanged
    /// (nothing recorded, nothing asked).
    #[test]
    fn a_trusted_directory_with_trust_always_records_nothing() {
        let g = trust_gate_with(
            std::path::Path::new("/x"),
            tui_mode(),
            TrustFlag::Always,
            true,
            true,
            never_recorded,
            never_asked,
        );
        assert!(matches!(g, TrustGate::Proceed));
    }

    /// `--trust` trusts for this process only: every command proceeds without
    /// asking or recording, and the process-scoped answer is marked.
    #[test]
    fn the_trust_flag_proceeds_without_asking_or_recording_in_every_mode() {
        for mode in [
            tui_mode(),
            TrustGateMode::Run {
                explicit_jail: false,
            },
            TrustGateMode::Models,
            TrustGateMode::Mcp,
            TrustGateMode::Acp,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let g = trust_gate_with(
                dir.path(),
                mode,
                TrustFlag::Once,
                false,
                true,
                never_recorded,
                never_asked,
            );
            assert!(matches!(g, TrustGate::Proceed), "{mode:?}");
            assert!(
                hrdr_agent::trust::is_trusted_for_process(dir.path()),
                "{mode:?}: process-scoped trust is marked"
            );
        }
    }

    /// `--trust-always` trusts for this process and records once — never asks.
    #[test]
    fn the_trust_always_flag_records_once_and_never_asks_in_every_mode() {
        for mode in [
            tui_mode(),
            TrustGateMode::Run {
                explicit_jail: false,
            },
            TrustGateMode::Models,
            TrustGateMode::Mcp,
            TrustGateMode::Acp,
        ] {
            let mut calls = 0;
            let g = trust_gate_with(
                std::path::Path::new("/x"),
                mode,
                TrustFlag::Always,
                false,
                true,
                |_| {
                    calls += 1;
                    Ok(())
                },
                never_asked,
            );
            assert!(matches!(g, TrustGate::Proceed), "{mode:?}");
            assert_eq!(calls, 1, "{mode:?}: one record call");
        }
    }

    /// A trusted prompt answer goes through the same recorder as
    /// `--trust-always`, once.
    #[test]
    fn a_trusted_prompt_answer_records_once() {
        let mut calls = 0;
        let g = trust_gate_with(
            std::path::Path::new("/x"),
            tui_mode(),
            TrustFlag::None,
            false,
            true,
            |_| {
                calls += 1;
                Ok(())
            },
            |_, _| TrustChoice::Trusted,
        );
        assert!(matches!(g, TrustGate::Proceed));
        assert_eq!(calls, 1);
    }

    /// A prompt trusted answer holds for this process even when recording
    /// fails: the shared `record_trust` path marks it first.
    #[test]
    fn a_trusted_prompt_answer_holds_for_the_process_when_recording_fails() {
        let dir = tempfile::tempdir().unwrap();
        let g = trust_gate_with(
            dir.path(),
            tui_mode(),
            TrustFlag::None,
            false,
            true,
            |_| Err(anyhow::anyhow!("store unavailable")),
            |_, _| TrustChoice::Trusted,
        );
        assert!(matches!(g, TrustGate::Proceed));
        assert!(
            hrdr_agent::trust::is_trusted_for_process(dir.path()),
            "the answer must hold for this process after a failed record"
        );
    }

    /// `hrdr run` has nobody to answer and a jailed run looked like success, so
    /// it refuses and names the directory, every flag before the prompt, and the
    /// explicit-jail audit path.
    #[test]
    fn run_in_an_untrusted_directory_refuses_with_the_directory_and_ways_out() {
        let cwd = std::path::Path::new("/untrusted/project");
        let gate = trust_gate_with(
            cwd,
            TrustGateMode::Run {
                explicit_jail: false,
            },
            TrustFlag::None,
            false,
            true,
            never_recorded,
            never_asked,
        );
        let TrustGate::Refuse(message) = gate else {
            panic!("an untrusted headless run must refuse");
        };
        assert!(message.contains("/untrusted/project"), "{message}");
        assert!(
            message.contains("put every flag before the prompt"),
            "{message}"
        );
        assert!(message.contains("--trust for this run"), "{message}");
        assert!(
            message.contains("--trust-always to remember it"),
            "{message}"
        );
        assert!(
            message.contains("--sandbox jail to audit it read-only"),
            "{message}"
        );
        assert!(
            message.contains("open hrdr here interactively once and trust it"),
            "{message}"
        );
    }

    /// The documented way to audit code you do not trust: an explicit `jail`
    /// sandbox keeps the old jailed run instead of refusing.
    #[test]
    fn run_in_an_untrusted_directory_runs_jailed_when_jail_was_explicitly_asked_for() {
        let g = trust_gate_with(
            std::path::Path::new("/x"),
            TrustGateMode::Run {
                explicit_jail: true,
            },
            TrustFlag::None,
            false,
            true,
            never_recorded,
            never_asked,
        );
        assert!(matches!(g, TrustGate::Jail));
    }

    /// `hrdr models` runs no agent, so the gate still answers `Jail` for an
    /// untrusted directory; its notice says its agent files are not read.
    #[test]
    fn models_in_an_untrusted_directory_keeps_jailing() {
        let g = trust_gate_with(
            std::path::Path::new("/x"),
            TrustGateMode::Models,
            TrustFlag::None,
            false,
            true,
            never_recorded,
            never_asked,
        );
        assert!(matches!(g, TrustGate::Jail));
    }

    /// A trusted directory short-circuits ahead of the headless refusal: adding
    /// a subcommand must not turn an answered directory into a refusal.
    #[test]
    fn headless_still_honours_an_existing_answer() {
        let g = trust_gate_with(
            std::path::Path::new("/x"),
            TrustGateMode::Run {
                explicit_jail: false,
            },
            TrustFlag::None,
            true,
            true,
            never_recorded,
            never_asked,
        );
        assert!(matches!(g, TrustGate::Proceed));
    }

    #[test]
    fn trust_path_headless_stderr() {
        let cwd = r"C:\work/mixed\literal";
        for (style, windows_label) in [
            (true, "C:/work/mixed/literal"),
            (false, r"C:\work\mixed\literal"),
        ] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "trust_gate::tests::trust_path_headless_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env("HRDR_TRUST_PATH_STYLE", style.to_string())
                .env("HRDR_TRUST_PATH_CWD", cwd)
                .output()
                .unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(output.status.success(), "{stderr}");
            let label = if cfg!(windows) { windows_label } else { cwd };
            assert_eq!(
                stderr.replace("\r\n", "\n"),
                format!(
                    "hrdr: {label} is not a trusted directory — put every flag before the prompt: --trust for this run, --trust-always to remember it, or --sandbox jail to audit it read-only; or open hrdr here interactively once and trust it.\n"
                )
            );
        }
    }

    #[test]
    #[ignore = "isolated stderr child"]
    fn trust_path_headless_child() {
        let cwd = std::path::PathBuf::from(std::env::var_os("HRDR_TRUST_PATH_CWD").unwrap());
        let style = std::env::var("HRDR_TRUST_PATH_STYLE")
            .unwrap()
            .parse()
            .unwrap();
        assert!(matches!(
            trust_gate_with(
                &cwd,
                TrustGateMode::Run {
                    explicit_jail: false,
                },
                TrustFlag::None,
                false,
                style,
                never_recorded,
                never_asked,
            ),
            TrustGate::Refuse(_)
        ));
    }

    #[test]
    fn jail_notice_text_in_both_path_styles() {
        let cwd = std::path::Path::new(r"C:\work/mixed\literal");
        for style in [true, false] {
            let label = if cfg!(windows) {
                if style {
                    "C:/work/mixed/literal"
                } else {
                    r"C:\work\mixed\literal"
                }
            } else {
                r"C:\work/mixed\literal"
            };
            assert_eq!(
                jail_notice(cwd, style),
                format!(
                    "hrdr: {label} is not a trusted directory — running in jail mode (read-only, no shell).\nhrdr: --sandbox jail stays jailed whether or not this directory is trusted."
                )
            );
        }
    }

    /// `hrdr models` runs no agent, so its notice says what applies instead of
    /// claiming a jail it does not enter.
    #[test]
    fn models_jail_notice_names_models_and_not_an_audit() {
        let cwd = std::path::Path::new(r"C:\work/mixed\literal");
        for style in [true, false] {
            let label = if cfg!(windows) {
                if style {
                    "C:/work/mixed/literal"
                } else {
                    r"C:\work\mixed\literal"
                }
            } else {
                r"C:\work/mixed\literal"
            };
            let notice = models_jail_notice(cwd, style);
            assert_eq!(
                notice,
                format!(
                    "hrdr: {label} is not a trusted directory — its agent files are not read.\nhrdr: hrdr models runs no agent; pass --trust or --trust-always to skip this notice, or open hrdr here interactively once to trust it."
                )
            );
            assert!(!notice.contains("audit"), "{notice}");
            assert!(!notice.contains("jail mode"), "{notice}");
        }
    }

    #[test]
    fn trust_recording_failure_stderr() {
        for style in [true, false] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "trust_gate::tests::trust_recording_failure_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env("HRDR_TRUST_PATH_STYLE", style.to_string())
                .output()
                .unwrap();
            let stdout = String::from_utf8(output.stdout).unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(output.status.success(), "{stdout}\n{stderr}");
            let expected = stdout
                .lines()
                .find_map(|line| line.strip_prefix("EXPECTED_NOTICE="))
                .expect("the child exercised the failing store");
            assert_eq!(
                stderr.replace("\r\n", "\n"),
                format!(
                    "{expected}\nhrdr: continuing for this session; it will not be remembered.\n"
                )
            );
        }
    }

    #[test]
    #[ignore = "isolated stderr child"]
    fn trust_recording_failure_child() {
        let style: bool = std::env::var("HRDR_TRUST_PATH_STYLE")
            .unwrap()
            .parse()
            .unwrap();
        let store = hrdr_agent::trust::trusted_dirs_path().unwrap();
        let sandbox = std::path::PathBuf::from(std::env::var_os("HRDR_TEST_SANDBOX").unwrap());
        assert!(store.starts_with(&sandbox));
        std::fs::create_dir_all(&store).unwrap();
        let cause = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&store)
            .unwrap_err();
        let raw = store.to_string_lossy();
        let label = if cfg!(windows) && style {
            raw.replace('\\', "/")
        } else {
            raw.into_owned()
        };
        println!(
            "EXPECTED_NOTICE=hrdr: could not record this directory as trusted: opening {label}: {cause}"
        );
        let mut asked = false;
        assert!(matches!(
            trust_gate_with(
                &sandbox,
                tui_mode(),
                TrustFlag::None,
                false,
                style,
                |c| hrdr_agent::trust::trust(c, style),
                |cwd, _| {
                    assert_eq!(cwd, sandbox);
                    asked = true;
                    TrustChoice::Trusted
                },
            ),
            TrustGate::Proceed
        ));
        assert!(asked);
        assert!(
            hrdr_agent::trust::is_trusted_for_process(&sandbox),
            "the trusted answer holds for this process even when recording failed"
        );
        assert!(!hrdr_agent::trust::is_trusted(&sandbox));
    }

    #[test]
    fn trust_path_style_preserves_question_and_choice() {
        let cwd = std::path::Path::new(r"C:\work/mixed\literal");
        for style in [true, false] {
            for choice in [TrustChoice::Untrusted, TrustChoice::Cancel] {
                let mut asked = false;
                let gate = trust_gate_with(
                    cwd,
                    tui_mode(),
                    TrustFlag::None,
                    false,
                    style,
                    never_recorded,
                    |actual, _| {
                        asked = true;
                        assert_eq!(actual.as_os_str(), cwd.as_os_str());
                        choice
                    },
                );
                assert!(asked);
                assert!(matches!(
                    (choice, gate),
                    (TrustChoice::Untrusted, TrustGate::Jail)
                        | (TrustChoice::Cancel, TrustGate::Stop)
                ));
            }
        }
    }

    #[test]
    fn declining_jails_and_cancelling_starts_nothing() {
        let jailed = trust_gate_with(
            std::path::Path::new("/x"),
            tui_mode(),
            TrustFlag::None,
            false,
            true,
            never_recorded,
            |_, _| TrustChoice::Untrusted,
        );
        assert!(matches!(jailed, TrustGate::Jail));
        let stopped = trust_gate_with(
            std::path::Path::new("/x"),
            tui_mode(),
            TrustFlag::None,
            false,
            true,
            never_recorded,
            |_, _| TrustChoice::Cancel,
        );
        assert!(matches!(stopped, TrustGate::Stop));
    }

    /// The bare-TUI trust question takes the session's jail answer from config,
    /// a flag and `--agent` under the same precedence `main` applies, computed
    /// only when the question is asked.
    #[test]
    fn the_tui_trust_mode_computes_the_sessions_jail_when_asked() {
        use hrdr_tools::SandboxMode;
        let ask =
            |config: &hrdr_agent::AgentConfig, agent: Option<&str>, flag: Option<SandboxMode>| {
                let mode = trust_gate_mode(None, false, config, agent, flag);
                let mut seen = None;
                let gate = trust_gate_with(
                    std::path::Path::new("/x"),
                    mode,
                    TrustFlag::None,
                    false,
                    true,
                    never_recorded,
                    |_, jailed| {
                        seen = Some(jailed);
                        TrustChoice::Cancel
                    },
                );
                assert!(matches!(gate, TrustGate::Stop));
                seen.expect("the question was asked")
            };
        let jail = hrdr_agent::AgentConfig {
            sandbox: SandboxMode::Jail,
            ..Default::default()
        };
        let open = hrdr_agent::AgentConfig {
            sandbox: SandboxMode::Write,
            ..Default::default()
        };
        assert!(ask(&jail, None, None));
        assert!(
            ask(&jail, Some("coder"), None),
            "config jail holds over a profile declaring nothing"
        );
        assert!(
            !ask(&jail, Some("coder"), Some(SandboxMode::None)),
            "a command-line sandbox flag replaces config jail"
        );
        assert!(ask(&open, Some("prisoner"), None), "prisoner is jailed");
        assert!(
            ask(&open, Some("prisoner"), Some(SandboxMode::None)),
            "built-in prisoner stays jailed under --yolo"
        );
        assert!(
            ask(&open, Some("prisoner"), Some(SandboxMode::Write)),
            "built-in prisoner stays jailed under --sandbox write"
        );
        assert!(!ask(&open, Some("coder"), None));
        assert!(
            !ask(&jail, Some("coder"), Some(SandboxMode::Write)),
            "a non-jail flag overrides config jail for a non-exempt profile"
        );
        hrdr_test_support::with_test_env(|tmp| {
            let agents = tmp.path().join("config").join("hrdr").join("agents");
            std::fs::create_dir_all(&agents).unwrap();
            for (name, declared) in [("builder", "write"), ("loose", "none"), ("warden", "jail")] {
                std::fs::write(
                    agents.join(format!("{name}.md")),
                    format!("---\nname: {name}\nsandbox: {declared}\n---\nbody\n"),
                )
                .unwrap();
            }
            for name in ["builder", "loose"] {
                assert!(
                    ask(&jail, Some(name), None),
                    "config jail holds over {name} declaring less"
                );
            }
            assert!(
                ask(&open, Some("warden"), None),
                "a user profile declaring jail says jailed"
            );
            assert!(
                !ask(&open, Some("warden"), Some(SandboxMode::None)),
                "a custom user jail profile loses to a non-jail command-line flag"
            );
            assert!(
                ask(&open, Some("warden"), Some(SandboxMode::Jail)),
                "a jail flag still jails a user jail profile"
            );
            assert!(
                ask(&jail, Some("warden"), Some(SandboxMode::Jail)),
                "a jail flag jails"
            );
            assert!(
                !ask(&jail, Some("warden"), Some(SandboxMode::Write)),
                "--sandbox write overrides both config jail and user declared jail"
            );
        });
    }

    /// The CLI call-site assembly carries `--agent` into the bare-TUI trust
    /// question, so a profile declaring `jail` decides its wording.
    #[test]
    fn the_cli_trust_mode_carries_the_agent_flag() {
        let cli = Cli::parse_from(["hrdr", "--agent", "prisoner"]);
        let config = hrdr_agent::AgentConfig::default();
        let mode = trust_gate_mode_for_cli(&cli, false, &config, None);
        let mut seen = None;
        let gate = trust_gate_with(
            std::path::Path::new("/x"),
            mode,
            TrustFlag::None,
            false,
            true,
            never_recorded,
            |_, jailed| {
                seen = Some(jailed);
                TrustChoice::Cancel
            },
        );
        assert!(matches!(gate, TrustGate::Stop));
        assert_eq!(
            seen,
            Some(true),
            "--agent prisoner's declared jail reaches the trust question through the CLI's agent flag"
        );
    }

    /// Cross-level conflicts and flags on commands that ignore them become
    /// clap usage errors.
    #[test]
    fn trust_flag_usage_errors_refuse_cross_level_conflicts_and_hub_or_peer() {
        for (argv, needle) in [
            (
                vec!["hrdr", "--trust", "run", "--trust-always", "hi"],
                "--trust-always",
            ),
            (
                vec!["hrdr", "--trust-always", "run", "--trust", "hi"],
                "--trust",
            ),
            (vec!["hrdr", "hub", "--trust"], "hrdr hub"),
            (vec!["hrdr", "hub", "--trust-always"], "hrdr hub"),
            (vec!["hrdr", "__peer", "list", "--trust"], "hrdr __peer"),
            (
                vec!["hrdr", "__peer", "list", "--trust-always"],
                "hrdr __peer",
            ),
            (
                vec!["hrdr", "__acp-mcp-proxy", "--trust"],
                "hrdr __acp-mcp-proxy",
            ),
            (
                vec!["hrdr", "__acp-mcp-proxy", "--trust-always"],
                "hrdr __acp-mcp-proxy",
            ),
        ] {
            let cli = Cli::parse_from(&argv);
            let err =
                trust_flag_usage_error(&cli).unwrap_or_else(|| panic!("must refuse {argv:?}"));
            let rendered = err.to_string();
            assert_eq!(err.exit_code(), 2, "{argv:?}: {rendered}");
            assert!(rendered.contains(needle), "{argv:?}: {rendered}");
        }
        let ok = Cli::parse_from(["hrdr", "run", "--trust", "hi"]);
        assert!(trust_flag_usage_error(&ok).is_none());
    }
}
