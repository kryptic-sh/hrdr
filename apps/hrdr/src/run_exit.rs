use std::io::Write;

use crate::chrome::print_error;
use crate::run_exit;

/// The run completed normally (`--json`: `done.reason` is `completed`).
pub const SUCCESS: u8 = 0;
/// Inside `hrdr run`, a `user_prompt` hook blocked the prompt; outside it
/// (the TUI, `hrdr models`, the hub, `__peer`, the man page, setup
/// failure), any failure.
pub const OTHER: u8 = 1;
/// clap's own usage error (also the legacy pre-run config/startup refusal
/// code for commands other than `hrdr run`).
pub const USAGE: u8 = 2;
/// The tool-round budget (`--max-steps` / `max_steps`) ran out.
pub const MAX_STEPS: u8 = 3;
/// The cost cap (`max_cost`) was reached.
pub const MAX_COST: u8 = 4;
/// A provider/model error (unknown model, request failure, auth) and any
/// other failure during the run.
pub const PROVIDER: u8 = 5;
/// A config or usage error — including a cost cap that cannot be enforced
/// because the model is unpriced, and `hrdr run` refusing an untrusted working
/// directory before any model call.
pub const CONFIG: u8 = 6;

/// `(code, meaning, event, label)` rows for the help table.
pub const TABLE: &[(u8, &str, &str, &str)] = &[
    (SUCCESS, "success", "done reason", "completed"),
    (
        OTHER,
        "a `user_prompt` hook blocked the prompt",
        "error kind",
        "other",
    ),
    (
        USAGE,
        "argument parsing error, printed by clap; no JSON event",
        "",
        "",
    ),
    (
        MAX_STEPS,
        "tool-round limit reached (`--max-steps`)",
        "done reason",
        "max_steps",
    ),
    (
        MAX_COST,
        "cost cap reached (`max_cost`)",
        "error kind",
        "max_cost",
    ),
    (
        PROVIDER,
        "provider/model error (model, request, auth) and any other failure during the run",
        "error kind",
        "provider",
    ),
    (
        CONFIG,
        "config or usage error, including `hrdr run` refusing an untrusted working directory and a cost cap that cannot be enforced because the model is unpriced",
        "error kind",
        "config",
    ),
];

/// The class of a `hrdr run` ending, shared by the exit status, the `--json`
/// event label and the documented table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunExitClass {
    Completed,
    MaxSteps,
    MaxCost,
    Provider,
    Config,
    Other,
}

impl RunExitClass {
    pub(crate) fn code(self) -> u8 {
        match self {
            Self::Completed => run_exit::SUCCESS,
            Self::MaxSteps => run_exit::MAX_STEPS,
            Self::MaxCost => run_exit::MAX_COST,
            Self::Provider => run_exit::PROVIDER,
            Self::Config => run_exit::CONFIG,
            Self::Other => run_exit::OTHER,
        }
    }

    /// The stable label in `done.reason` / `error.kind`.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::MaxSteps => "max_steps",
            Self::MaxCost => "max_cost",
            Self::Provider => "provider",
            Self::Config => "config",
            Self::Other => "other",
        }
    }
}

/// A failed headless run: its class plus the error to print on stderr.
pub(crate) struct HeadlessFailure {
    pub(crate) class: RunExitClass,
    pub(crate) error: anyhow::Error,
}

/// Classify a failed turn from its typed signals, never from message text.
/// A `user_prompt` hook block is `Other`; anything that is not one of the typed
/// signals is a provider/model failure (covering every unclassified run error).
pub(crate) fn classify_run_error(error: &anyhow::Error) -> RunExitClass {
    if error
        .downcast_ref::<hrdr_agent::BudgetCapReached>()
        .is_some()
    {
        RunExitClass::MaxCost
    } else if error
        .downcast_ref::<hrdr_agent::UnpricedBudgetRefusal>()
        .is_some()
    {
        RunExitClass::Config
    } else if error
        .downcast_ref::<hrdr_agent::UserPromptHookBlocked>()
        .is_some()
    {
        RunExitClass::Other
    } else {
        RunExitClass::Provider
    }
}

/// `hrdr run --help`'s exit-code table, generated from [`run_exit::TABLE`].
pub(super) fn run_exit_help() -> String {
    use std::fmt::Write as _;
    let mut out = String::from("Exit codes:\n");
    for (code, meaning, event, label) in run_exit::TABLE {
        if event.is_empty() {
            let _ = writeln!(out, "  {code}  {meaning}");
        } else {
            let _ = writeln!(out, "  {code}  {meaning} — {event} `{label}`");
        }
    }
    out.trim_end().to_string()
}

/// Emit the `--json` `error` event for a failed headless run.
pub(super) fn emit_run_json_error(class: RunExitClass, message: &str) {
    println!(
        "{}",
        serde_json::json!({"type": "error", "kind": class.label(), "message": message})
    );
    let _ = std::io::stdout().flush();
}

/// Finish a failure while setting up the command: the config/usage class for
/// `hrdr run` (with the `--json` `error` event), preserving the old exit code
/// for the other commands.
pub(super) fn setup_failure(error: anyhow::Error, is_run: bool, run_json: bool) -> u8 {
    if run_json {
        emit_run_json_error(RunExitClass::Config, &format!("{error:#}"));
    }
    print_error(&error);
    if is_run {
        run_exit::CONFIG
    } else {
        run_exit::OTHER
    }
}

#[cfg(test)]
mod run_exit_tests {
    use crate::{Cli, run_exit};
    use clap::CommandFactory;

    /// `hrdr run --help` renders every row of `run_exit::TABLE`, so the help
    /// table and the exit-code constants cannot drift apart.
    #[test]
    fn run_help_table_matches_run_exit_table() {
        let mut command = Cli::command();
        let run = command.find_subcommand_mut("run").expect("run subcommand");
        let help = run.render_long_help().to_string();
        assert!(help.contains("Exit codes:"), "{help}");
        for (code, meaning, event, label) in run_exit::TABLE {
            let row = if event.is_empty() {
                format!("  {code}  {meaning}")
            } else {
                format!("  {code}  {meaning} — {event} `{label}`")
            };
            assert!(help.contains(&row), "help missing {row:?}:\n{help}");
        }
    }
}
