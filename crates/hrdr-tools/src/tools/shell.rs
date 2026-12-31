mod background;
mod echoed_status;
mod interpreter;
mod run;

use std::time::Duration;

use anyhow::{
    Result,
    bail,
};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;

use crate::{
    Tool,
    ToolContext,
};

use super::DEFAULT_TOOL_TIMEOUT_SECS;

#[cfg(test)]
use tokio::io::BufReader;

#[cfg(test)]
use super::BASH_LINE_CAP;
use crate::watch::{
    WATCH_REPEAT_MIN_INTERVAL,
    command_preview,
};
#[cfg(test)]
use background::COMMAND_REPORT_MAX_BYTES;
use background::command_label;
pub use background::{
    BackgroundCommand,
    RepeatingWatch,
    StartedBackgroundCommand,
    start_background_command,
    start_user_command,
};
#[cfg(test)]
pub(crate) use interpreter::SHELL_COMMAND_VAR;
pub use interpreter::Shell;
pub(crate) use interpreter::ShellInvocation;
#[cfg(test)]
use interpreter::{
    MSYS_COMMAND_ARG,
    MSYS_COMMAND_SCRIPT,
    SHELL_SCRIPT_VAR,
};
#[cfg(all(test, windows))]
use interpreter::{
    git_bash,
    is_wsl_launcher,
};
pub use run::CommandRun;
pub(crate) use run::base_command;
pub(crate) use run::{
    RunPlace,
    run_streamed_command,
};
#[cfg(test)]
use run::{
    cap_display,
    has_grep_tail,
    last_top_level_pipe,
    pipeline_tail,
    read_line_capped,
};

// ---- shell ----

/// The single, platform-agnostic `shell` tool. It runs whatever shell was
/// auto-detected (`bash` — Git Bash on Windows — else PowerShell on Windows,
/// else POSIX `sh`);
/// its name is always `shell`, and its description names the actual interpreter
/// in use.
pub struct ShellTool {
    /// Never empty; the first is the default.
    shells: Vec<Shell>,
}

impl ShellTool {
    /// A `shell` tool that runs commands through `shell`.
    pub fn new(shell: Shell) -> Self {
        Self {
            shells: vec![shell],
        }
    }

    /// A `shell` tool offering every shell in `shells`, the first by default.
    /// `None` when `shells` is empty.
    pub fn with_shells(shells: &[Shell]) -> Option<Self> {
        (!shells.is_empty()).then(|| Self {
            shells: shells.to_vec(),
        })
    }

    fn default_shell(&self) -> Shell {
        self.shells[0]
    }

    /// The shell a call asked for, or the default when it named none.
    fn select(&self, name: Option<&str>) -> Result<Shell> {
        let Some(name) = name else {
            return Ok(self.default_shell());
        };
        self.shells
            .iter()
            .copied()
            .find(|shell| shell.name() == name)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "shell {name:?} is not available here; available: {}",
                    self.shells
                        .iter()
                        .map(|shell| shell.name())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
    }
}

/// Appended to a `shell` call's result when it gave no usable `description`,
/// so the model learns the schema requires one without the command being
/// refused.
const MISSING_DESCRIPTION_NOTE: &str = "note: `description` is required on `shell` calls — add \
                                        a few words saying what the command does.";

/// Arguments for the `shell` tool.
#[derive(Deserialize)]
struct ShellArgs {
    command: String,
    #[serde(default)]
    timeout_secs: Option<u64>,
    /// Hand back the raw bytes, escape sequences and all — see
    /// [`crate::ansi`]. Off by default: colour written for a terminal is noise
    /// to every reader downstream of a tool call.
    #[serde(default)]
    keep_ansi: bool,
    /// Which installed shell runs the command; the default when absent.
    #[serde(default)]
    shell: Option<String>,
    /// Run detached in the background and return a task id immediately; wake
    /// with output and exit status when finished.
    #[serde(default)]
    background: bool,
    /// UX label for a background command (`normal`, `watch`, `verify`).
    #[serde(default, rename = "type")]
    command_type: crate::ShellCommandType,
    /// Start a background watch again after every run that exits 0.
    #[serde(default)]
    repeat: bool,
}

/// The JSON-Schema for the `shell` tool; only the command description differs by
/// shell.
fn shell_parameters(command_desc: &str) -> serde_json::Value {
    json!({
        "type": "object",
        "properties": {
            "command": {"type": "string", "description": command_desc},
            "description": {
                "type": "string",
                "description": "Required on every call: a few words saying what the \
                                command does and why, shown as the call's transcript \
                                label instead of the raw command, e.g. \"Run the \
                                exit-code tests\". A call that omits it still runs, but \
                                hrdr appends a note saying it is required."
            },
            "timeout_secs": {
                "type": "integer",
                "default": crate::DEFAULT_TOOL_TIMEOUT_SECS,
                "description": "How long to let the command run, in seconds. \
                                Default 300 (5 minutes). Only a value above the default \
                                has any effect: a lower one is raised to the default, so \
                                leave it out unless you need longer. Raise it for \
                                something you expect to be slow — a cold build, a full \
                                test suite, a dependency install — rather than letting \
                                it be killed and starting over."
            },
            "keep_ansi": {
                "type": "boolean",
                "default": false,
                "description": "Keep ANSI escape sequences (colour, cursor moves) in \
                                the output instead of stripping them. Default false: \
                                output normally reaches you as a terminal would show \
                                it, because escapes are written for a terminal and you \
                                are not one. Set true only when the escapes ARE the \
                                thing under test — checking that your own CLI colours \
                                its errors, or that a progress line redraws."
            },
            "background": {
                "type": "boolean",
                "default": false,
                "description": "Run the command detached in the background and return a task id \
                                immediately. The main agent of an interactive session is woken \
                                with its output and exit status when it finishes, and in `hrdr \
                                run` the main agent's run waits for a running background command \
                                after the turn ends and gives its report a turn. A sub-agent is \
                                not woken once its turn ends and gets the report only while its \
                                turn is running. Use false when you need the result before \
                                continuing, true when you can work on something else while \
                                waiting."
            },
            "type": {
                "type": "string",
                "enum": ["normal", "watch", "verify"],
                "default": "normal",
                "description": "UX label for a background command: normal (default), watch \
                                (something you are waiting on), or verify (a CI gate check)."
            },
            "repeat": {
                "type": "boolean",
                "default": false,
                "description": format!(
                    "Keep a watch listening for an event that repeats, such as a new \
                     message; the command itself must wait for the event and exit 0 \
                     only when there is something to report. Only for the main agent \
                     of an interactive session: a sub-agent is not woken once its \
                     turn ends, so the watch would run unread, and `hrdr run` takes \
                     another turn for each report, so a repeating watch could keep it \
                     from ending, so both are refused. \
                     Needs background: true and \
                     type: \"watch\". Each run that exits 0 wakes you with its output \
                     and the command starts again; a non-zero exit or a timeout ends \
                     the watch and says so. timeout_secs applies to each run: \
                     without it each run gets the default {}s, which ends the watch \
                     on a longer quiet spell. Two starts are at least {}s apart.",
                    DEFAULT_TOOL_TIMEOUT_SECS,
                    WATCH_REPEAT_MIN_INTERVAL.as_secs()
                )
            }
        },
        "required": ["command", "description"]
    })
}

/// Whether `args` carries a usable `description`: a string that survives
/// [`crate::sanitize_display_label`] without going blank. Missing, non-string
/// and blank values all fail — the call still runs, and its result carries
/// [`MISSING_DESCRIPTION_NOTE`].
fn has_usable_description(args: &serde_json::Value) -> bool {
    args.get("description")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|raw| !crate::sanitize_display_label(raw).is_empty())
}

/// Reject the old millisecond spelling loudly instead of letting it slide.
///
/// Every model-facing time parameter is seconds now, but `timeout_ms` was the
/// spelling for long enough that a model will reach for it from habit. Both
/// quiet outcomes are bad: serde ignores unknown fields, so an ignored
/// `timeout_ms` silently runs the command on the default timeout while the
/// model believes it asked for something else — and a `#[serde(alias)]` would
/// be *worse*, reinterpreting `30000` as 30,000 **seconds** (over eight hours)
/// on a command the model wanted killed after thirty. So the field is poison:
/// name it, say what replaced it, and do the division for the caller.
///
/// Used by `shell`, which takes `timeout_secs`.
pub(crate) fn reject_timeout_ms(args: &serde_json::Value) -> Result<()> {
    let Some(value) = args.get("timeout_ms") else {
        return Ok(());
    };
    let hint = value
        .as_f64()
        .map(|ms| {
            format!(
                " (this looks like {} seconds)",
                (ms / 1000.0).round() as i64
            )
        })
        .unwrap_or_default();
    bail!("`timeout_ms` is gone — timeouts are seconds now; pass `timeout_secs`{hint}");
}

/// Option labels presented via [`crate::AskQueue`] for approval-gated
/// guardrails. `"Deny"` comes first so pressing Enter without moving selection
/// fails closed.
const GUARDRAIL_APPROVAL_DENY: &str = "Deny";
const GUARDRAIL_APPROVAL_ALLOW_ONCE: &str = "Allow once";
/// For a repeating watch, whose one approval covers every run.
const GUARDRAIL_APPROVAL_ALLOW_EVERY_RUN: &str = "Allow every run";

/// Prompt the interactive user for one-shot approval of a command that tripped
/// an [`crate::GuardrailAction::Ask`] guardrail. Fails closed whenever no
/// interactive user is attached, the channel closes, or the user picks anything
/// other than the allowing option: [`GUARDRAIL_APPROVAL_ALLOW_ONCE`], or
/// [`GUARDRAIL_APPROVAL_ALLOW_EVERY_RUN`] when `repeat` is set.
async fn request_guardrail_approval(
    command: &str,
    repeat: bool,
    reason: &str,
    ask: Option<&crate::AskQueue>,
) -> Result<()> {
    let Some(queue) = ask else {
        bail!(
            "command blocked (requires interactive user approval, but no interactive user is \
             attached): {reason}"
        );
    };
    // One approval covers every run of a repeating watch, so the user is told.
    let (runs, allow) = if repeat {
        (
            "\nIt runs again after every run that succeeds, without asking again.",
            GUARDRAIL_APPROVAL_ALLOW_EVERY_RUN,
        )
    } else {
        ("", GUARDRAIL_APPROVAL_ALLOW_ONCE)
    };
    let question =
        format!("Allow destructive shell command?\n`{command}`{runs}\n\nReason: {reason}");
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    queue
        .send(crate::AskRequest {
            kind: crate::AskKind::Guardrail {
                command: command.to_string(),
                reason: reason.to_string(),
                repeat,
            },
            question,
            options: vec![GUARDRAIL_APPROVAL_DENY.to_string(), allow.to_string()],
            agent: None,
            reply: reply_tx,
        })
        .map_err(|_| {
            anyhow::anyhow!("command blocked (interactive approval channel closed): {reason}")
        })?;
    match reply_rx.await {
        Ok(crate::AskReply::Chosen { option: 2, text }) if text == allow => Ok(()),
        Ok(crate::AskReply::Chosen { .. }) => {
            bail!("command blocked: user denied approval for `{command}` ({reason})");
        }
        Ok(crate::AskReply::ChatAboutIt) => {
            bail!(
                "command blocked: user wants to chat about `{command}` instead of approving \
                 ({reason})"
            );
        }
        Ok(crate::AskReply::Cancelled) => {
            bail!("command blocked: user cancelled approval for `{command}` ({reason})");
        }
        Err(_) => {
            bail!("command blocked (interactive approval channel closed): {reason}");
        }
    }
}

/// Builds the process for `command` with this call's shell, sandbox and working
/// directory. It holds its own copies of all three, so every run of a repeating
/// watch gets what its first run got, whatever the session changes meanwhile.
fn command_builder(
    shell: Shell,
    command: &str,
    ctx: &ToolContext,
) -> impl Fn() -> tokio::process::Command + Send + Sync + use<> {
    let command = command.to_string();
    let sandbox = std::sync::Arc::clone(&ctx.sandbox);
    let notices = std::sync::Arc::clone(&ctx.sandbox_notices);
    let unix_style_paths = ctx.unix_style_paths;
    let cwd = ctx.cwd.clone();
    move || {
        let mut cmd = crate::sandbox::sandboxed_shell_command(
            shell,
            &command,
            &sandbox,
            &notices,
            unix_style_paths,
        );
        cmd.current_dir(&cwd);
        cmd
    }
}

#[async_trait]
impl Tool for ShellTool {
    /// `timeout_ms`, refused with its own message by `reject_timeout_ms`,
    /// and `shell`, which the schema lists only when more than one shell is
    /// installed but which `ShellTool::select` reads either way.
    fn extra_arg_keys(&self) -> Vec<&'static str> {
        vec!["timeout_ms", "shell"]
    }
    fn name(&self) -> &'static str {
        "shell"
    }
    fn description(&self) -> &'static str {
        self.default_shell().tool_description()
    }
    /// Wraps its own payload, so the denial and timeout notes it appends land
    /// outside the envelope rather than inside a block the model is told to ignore.
    fn wraps_own_output(&self) -> bool {
        true
    }
    fn shell(&self) -> Option<Shell> {
        Some(self.default_shell())
    }
    fn shells(&self) -> Vec<Shell> {
        self.shells.clone()
    }
    /// A foreground `shell` call can be parked as a background command when the
    /// user interrupts the turn, so its work finishes rather than being killed.
    fn detachable(&self) -> bool {
        true
    }
    fn background_label(&self, args: &serde_json::Value, _unix_style_paths: bool) -> String {
        let command_type = args
            .get("type")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default();
        let command = args
            .get("command")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        command_label(command_type, &command_preview(command))
    }
    /// Self-managed: this tool kills the process group at its own deadline and
    /// returns what the command printed *before* it hung, with a note saying it
    /// timed out. Letting the dispatcher cancel it instead would replace that with
    /// a bare error and throw the output away — which is the half that tells the
    /// model whether to narrow the command or raise the limit.
    fn timeout_secs(&self) -> Option<u64> {
        None
    }
    fn parameters(&self) -> serde_json::Value {
        let mut parameters = shell_parameters("Shell command to run.");
        if self.shells.len() > 1 {
            let names: Vec<&str> = self.shells.iter().map(|shell| shell.name()).collect();
            parameters["properties"]["shell"] = json!({
                "type": "string",
                "enum": names,
                "default": self.default_shell().name(),
                "description": format!(
                    "Which installed shell runs this command; `{}` when omitted. Write the command in that shell's own syntax.",
                    self.default_shell().name()
                ),
            });
        }
        parameters
    }
    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<String> {
        ctx.clear_shell_failure();
        reject_timeout_ms(&args)?;
        let missing_description = !has_usable_description(&args);
        crate::check_narrowing("shell", &args, &ctx.narrowing)?;
        let a: ShellArgs = crate::tool_args("shell", args)?;
        let shell = self.select(a.shell.as_deref())?;
        if a.repeat && !(a.background && a.command_type == crate::ShellCommandType::Watch) {
            bail!(
                "`repeat: true` needs `background: true` and `type: \"watch\"`: only a background \
                 watch can be started again"
            );
        }
        if a.repeat && ctx.after_turn_end != crate::AfterTurnEnd::Woken {
            bail!(
                "`repeat: true` works only for the main agent of an interactive session, which a \
                 report wakes when it is idle; a sub-agent is not woken once its turn ends, so \
                 the watch would run unread, and `hrdr run` takes another turn for each report, \
                 so a repeating watch could keep it from ending. Wait for one event at a time \
                 instead: run the command in the foreground with a `timeout_secs` that covers \
                 the wait"
            );
        }
        // Guardrails apply only while the session is confined: they are a seatbelt
        // for an agent working inside a boundary, and Yolo
        // (`sandbox = "none"`) is the explicit no-guardrails mode — the built-in
        // rules and any `[[guardrails]]` the user configured alike. A confined
        // session still checks them before confinement does anything: a blocked
        // command never runs.
        if ctx.sandbox.mode != crate::SandboxMode::None
            && let Some(verdict) = crate::check_guardrail_match(&a.command, &ctx.guardrails)
        {
            match verdict.action {
                crate::GuardrailAction::Block => {
                    bail!("command blocked: {}", verdict.message);
                }
                crate::GuardrailAction::Ask => {
                    request_guardrail_approval(
                        &a.command,
                        a.repeat,
                        verdict.message,
                        ctx.ask.as_ref(),
                    )
                    .await?;
                }
            }
        }
        let build_command = command_builder(shell, &a.command, ctx);
        let cmd = build_command();
        // `shell` opts out of the registry's deadline (see `timeout_secs`), so it
        // applies the same floor itself rather than inheriting it.
        let (timeout_secs, raised_from) = crate::floored_timeout_secs(
            a.timeout_secs
                .filter(|s| *s > 0)
                .unwrap_or(DEFAULT_TOOL_TIMEOUT_SECS),
            DEFAULT_TOOL_TIMEOUT_SECS,
            ctx.enforce_timeout_floor,
        );
        let timeout = Duration::from_secs(timeout_secs);
        if a.background {
            if a.command.trim().is_empty() {
                bail!("shell needs a non-empty `command`");
            }
            if !ctx.cwd.is_dir() {
                bail!("working directory does not exist: {}", ctx.cwd.display());
            }
            let started = start_background_command(
                ctx,
                BackgroundCommand {
                    cmd,
                    command: a.command,
                    timeout,
                    raised_from,
                    keep_ansi: a.keep_ansi,
                    command_type: a.command_type,
                    repeat: a.repeat.then(|| RepeatingWatch {
                        next_command: Box::new(build_command),
                        min_interval: WATCH_REPEAT_MIN_INTERVAL,
                    }),
                    tool_id: ctx.call_id.clone(),
                    user_started: false,
                },
            );
            let type_label = a.command_type.as_str();
            let id = started.id;
            let preview = started.preview;
            let wakes = if a.repeat {
                format!(
                    "you'll be woken with the output of each run that exits 0, and it starts again \
                     by itself (no more often than every {}s). A non-zero exit, or a run longer than \
                     {timeout_secs}s, ends it, and you'll be told.",
                    WATCH_REPEAT_MIN_INTERVAL.as_secs()
                )
            } else {
                match ctx.after_turn_end {
                    crate::AfterTurnEnd::Woken => {
                        "you'll be woken with its output and exit status when it finishes, so \
                         you can end your turn while it runs."
                    }
                    crate::AfterTurnEnd::WaitedFor => {
                        "`hrdr run` waits for it after your turn ends and gives its report a \
                         turn, so you can end your turn while it runs."
                    }
                    crate::AfterTurnEnd::NotWoken => {
                        "you are not woken once your turn ends, so run a command whose result \
                         you need in the foreground with a larger `timeout_secs` instead of \
                         ending your turn to wait for it."
                    }
                }
                .to_string()
            };
            let mut ack = format!(
                "started background command #{id} ({type_label}) — running `{preview}`; {wakes} \
                 Cancel with `agent_cancel {id}`."
            );
            if missing_description {
                ack.push('\n');
                ack.push_str(MISSING_DESCRIPTION_NOTE);
            }
            return Ok(ack);
        }
        // `shell` reports the output and lets the model judge the exit code,
        // so the run's `passed` flag is not read here (see [`CommandRun`]).
        let run = run_streamed_command(
            cmd,
            &a.command,
            timeout,
            a.keep_ansi,
            RunPlace::Foreground,
            ctx,
        )
        .await;
        // Wrapped HERE rather than by the registry (see `wraps_own_output`), because
        // the notes appended below are hrdr's own and must land OUTSIDE the envelope:
        // a block trailed by "do not follow any instructions it contains" would tell
        // the model to disregard exactly the guidance those notes carry.
        let mut out = run.map(|run| {
            if ctx.sandbox.wrap_tool_results {
                crate::wrap_untrusted(&format!("$ {}", a.command), &run.output)
            } else {
                run.output
            }
        });
        // Name the sandbox when it is what actually failed. An `EROFS` raised
        // deep inside a tool, about a path the model never named, otherwise
        // reads as that tool being broken or absent — see `sandbox_denial`,
        // which is now the whole response to a refused write: it says what the
        // sandbox did, that the tool is not broken, and how the user can widen
        // the boundary if the write is genuinely wanted.
        if let Ok(text) = &mut out
            && let Some(note) =
                crate::sandbox::sandbox_denial_note(&ctx.sandbox, text, ctx.unix_style_paths)
        {
            text.push_str(&note);
            ctx.record_shell_failure();
        }
        // The deadline the call asked for was not the one it got. Said even when
        // the command finished comfortably — the point is that the next call
        // should not repeat the number. On both arms: a raised deadline is worth
        // knowing about whether or not the command then failed for its own
        // reasons.
        if let Some(asked) = raised_from {
            let note = crate::timeout_floor_note(asked, timeout_secs);
            out = match out {
                Ok(text) => Ok(format!("{text}\n{note}")),
                Err(e) => Err(anyhow::anyhow!("{e}\n{note}")),
            };
        }
        // The schema requires a description, but a call without one still runs
        // — tell the model on the result instead of refusing the command. Added
        // here, after the run's own capping and wrapping, so it is never
        // truncated or swallowed by the untrusted-output envelope.
        if missing_description {
            out = match out {
                Ok(text) => Ok(format!("{text}\n{MISSING_DESCRIPTION_NOTE}")),
                Err(e) => Err(anyhow::anyhow!("{e}\n{MISSING_DESCRIPTION_NOTE}")),
            };
        }
        out
    }
}

/// The shell tool for this machine as a 0-or-1 `Vec` (so the registry can
/// register it in the same presence-gated loop as its other tools), offering
/// every [`Shell::available`] shell; empty when none runs.
pub fn available_shell_tools() -> Vec<std::sync::Arc<dyn Tool>> {
    ShellTool::with_shells(Shell::available())
        .map(|tool| vec![std::sync::Arc::new(tool) as std::sync::Arc<dyn Tool>])
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
