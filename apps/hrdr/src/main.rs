//! `hrdr` — herder: an agentic coding harness.
//!
//! No subcommand launches the interactive TUI. `hrdr run <task>` runs a single
//! turn headlessly, streaming to stdout (scriptable, pipeable).
//! `hrdr models` lists available models from the configured endpoint.
//!
//! hrdr talks to any running OpenAI-compatible endpoint; name the model you want
//! as `provider://model` (`--model chatgpt://gpt-5.5`). The endpoint is a property
//! of the PROVIDER — a built-in preset, or a `[providers.<name>]` table in
//! config.toml — so a server of your own is a provider you define, not a flag. It
//! does not manage a model server — start your own (infr, llama.cpp, vLLM, …) or
//! point at a hosted provider.

// Every test in this crate — including one written tomorrow by someone who read none
// of this — runs with `$HOME` and the XDG roots pointed at a throwaway directory. The
// `extern crate` is what links `hrdr-test-support`'s life-before-main ctor into this
// test binary; rustc drops a dependency nothing references, and a dropped ctor is a
// test writing the developer's real sessions. Do not remove it.
#[cfg(test)]
extern crate hrdr_test_support;

mod headless_messaging;
mod hub_cli;
mod logging;
mod peer_cli;

use std::io::Write;
use std::time::Duration;

use anyhow::Result;
use clap::{Parser, Subcommand};
use hrdr_agent::{Agent, AgentConfig, AgentEvent, TurnEndReason};

/// The `hrdr` wordmark: printed above `--help`, and animated in the TUI's
/// session header (passed to [`hrdr_tui::run`], which embeds no art of its own).
const LOGO_ART: &str = include_str!("../art.txt");

/// `hrdr run` exit statuses — the one place the codes live. The docs table in
/// `docs/sessions.md`, the README and `hrdr run --help` all use these classes.
mod run_exit {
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
    /// A config or usage error, including a cost cap that cannot be enforced
    /// because the model is unpriced.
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
            "config or usage error, including a cost cap that cannot be enforced because the model is unpriced",
            "error kind",
            "config",
        ),
    ];
}

/// `hrdr run --help`'s exit-code table, generated from [`run_exit::TABLE`].
fn run_exit_help() -> String {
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

/// The class of a `hrdr run` ending, shared by the exit status, the `--json`
/// event label and the documented table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunExitClass {
    Completed,
    MaxSteps,
    MaxCost,
    Provider,
    Config,
    Other,
}

impl RunExitClass {
    fn code(self) -> u8 {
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
    fn label(self) -> &'static str {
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

/// Print an error on stderr the way `main`'s `Result` used to, so scripts and
/// tests see the same diagnostic.
fn print_error(error: &(impl std::fmt::Debug + ?Sized)) {
    eprintln!("Error: {error:?}");
}

/// Emit the `--json` `error` event for a failed headless run.
fn emit_run_json_error(class: RunExitClass, message: &str) {
    println!(
        "{}",
        serde_json::json!({"type": "error", "kind": class.label(), "message": message})
    );
    let _ = std::io::stdout().flush();
}

/// Emit the `--json` `done` event carrying why the turn ended.
fn emit_done_json(reason: TurnEndReason) {
    println!(
        "{}",
        serde_json::json!({"type": "done", "reason": reason.as_str()})
    );
    let _ = std::io::stdout().flush();
}

/// Account for one `agent.run` in `run_headless`: remember a step-limited end
/// and emit the `done` event the turn's `TurnDone` deferred.
fn note_headless_turn_end(
    agent: &Agent,
    json: bool,
    saw_turn_done: &std::cell::Cell<bool>,
    hit_max_steps: &mut bool,
) {
    if agent.last_turn_end() == TurnEndReason::MaxSteps {
        *hit_max_steps = true;
    }
    if json && saw_turn_done.get() {
        emit_done_json(agent.last_turn_end());
        saw_turn_done.set(false);
    }
}

/// A failed headless run: its class plus the error to print on stderr.
struct HeadlessFailure {
    class: RunExitClass,
    error: anyhow::Error,
}

/// Finish a failure while setting up the command: the config/usage class for
/// `hrdr run` (with the `--json` `error` event), preserving the old exit code
/// for the other commands.
fn setup_failure(error: anyhow::Error, is_run: bool, run_json: bool) -> u8 {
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

/// Whether a headless run colours its stderr chrome.
///
/// Decided once, from three things, and all three have to agree:
///
/// * **stderr is a terminal.** `hrdr run … 2>build.log` should leave a log a
///   person can read, not one with escape codes wrapped round every line. This
///   is the case that actually bites — a headless run is the thing people pipe.
/// * **`NO_COLOR` is unset or empty**, per <https://no-color.org>. hrdr already
///   sets this on every subprocess it spawns (`hrdr_tools`'s shell), so honouring
///   it for hrdr's own output is consistency, not a new convention.
/// * **`TERM` is not `dumb`.**
///
/// Colour itself goes out through crossterm rather than as bytes written by
/// hand: on a Windows console that cannot enable VT processing, crossterm sets
/// the attribute through the WinAPI instead, where a literal escape sequence
/// would have printed as garbage.
fn colour_stderr() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        use std::io::IsTerminal;
        colour_wanted(
            std::io::stderr().is_terminal(),
            std::env::var_os("NO_COLOR").as_deref(),
            std::env::var_os("TERM").as_deref(),
        )
    })
}

/// [`colour_stderr`]'s decision, apart from where its inputs come from.
fn colour_wanted(
    stderr_is_terminal: bool,
    no_color: Option<&std::ffi::OsStr>,
    term: Option<&std::ffi::OsStr>,
) -> bool {
    stderr_is_terminal && no_color.is_none_or(|v| v.is_empty()) && term.is_none_or(|t| t != "dumb")
}

/// One line of headless chrome on stderr: `styled` in `colour`, then `rest`
/// unstyled, then a newline. Uncoloured, it is the same text with nothing
/// around it — the layout never depends on the colour being there.
fn chrome_line(colour: crossterm::style::Color, styled: &str, rest: &str) {
    use crossterm::style::{Print, ResetColor, SetForegroundColor};
    let mut err = std::io::stderr();
    if colour_stderr() {
        let _ = crossterm::execute!(
            err,
            SetForegroundColor(colour),
            Print(styled),
            ResetColor,
            Print(rest),
            Print("\n"),
        );
    } else {
        let _ = writeln!(err, "{styled}{rest}");
    }
}

/// Strip control characters that could act on the user's terminal — an OSC
/// sequence (`ESC ] 52 ; …` writes the clipboard), title spoofing, cursor
/// motion — from text headed for a headless stdout/stderr sink, keeping the
/// layout whitespace (`\t`, `\n`). The TUI path never needs this (ratatui
/// drops control-char graphemes), but `hrdr run` / `hrdr -p` print raw
/// strings: a file the model reproduces verbatim, or a hostile provider's
/// reply, would otherwise reach the terminal unfiltered. Borrowed when the
/// text is already clean, so the hot path allocates nothing.
fn sanitize_terminal_text(text: &str) -> std::borrow::Cow<'_, str> {
    let keep = |c: char| c == '\t' || c == '\n' || !c.is_control();
    if text.chars().all(keep) {
        return std::borrow::Cow::Borrowed(text);
    }
    std::borrow::Cow::Owned(text.chars().filter(|&c| keep(c)).collect())
}

/// A chrome fragment with no newline — streamed tool output, which arrives in
/// chunks that must not each become a line.
fn chrome_fragment(colour: crossterm::style::Color, text: &str) {
    use crossterm::style::{Print, ResetColor, SetForegroundColor};
    let mut err = std::io::stderr();
    if colour_stderr() {
        let _ = crossterm::execute!(err, SetForegroundColor(colour), Print(text), ResetColor);
    } else {
        let _ = write!(err, "{text}");
    }
    let _ = err.flush();
}

#[derive(Parser)]
#[command(
    name = "hrdr",
    version,
    about = "hrdr — herder: a fast, agentic coding harness for OpenAI-compatible models.",
    before_help = LOGO_ART,
    // `hrdr run …` / `hrdr models` are subcommands; anything else trailing is a
    // command for the TUI to run at startup. Subcommand names always win — even
    // after a global flag (`hrdr --model X run "hi"` is a headless run), which
    // is why `args_conflicts_with_subcommands` is NOT set: clap then stops
    // recognizing subcommand names once any flag has been parsed. The mutual
    // exclusion survives anyway: once the trailing `input` starts consuming,
    // clap's `trailing_var_arg` swallows every later word, so a TUI command and
    // a subcommand can never both be present.
    subcommand_precedence_over_arg = true,
)]
struct Cli {
    /// Print the executable's build identity and exit.
    #[arg(long)]
    build_info: bool,

    /// The model to run, as `provider://model` (`chatgpt://gpt-5.5`,
    /// `openrouter://deepseek/deepseek-chat`) — which also sets the provider's
    /// endpoint and key — or a bare model id (`gpt-5.5`), which is that model on
    /// the provider already in effect. Default: $HRDR_MODEL.
    #[arg(long, global = true, value_name = "PROVIDER://MODEL|MODEL")]
    model: Option<String>,

    /// Use vim keybindings in the input pane (default: plain claude-style input).
    #[arg(long, global = true)]
    vim: bool,

    /// Path to an hjkl theme TOML for the TUI (default: bundled dark theme).
    #[arg(long, global = true)]
    theme: Option<String>,

    /// Reasoning effort for reasoning models: minimal, low, medium, or high
    /// (sent as `reasoning_effort`; other values are status-bar labels only).
    #[arg(long, global = true)]
    effort: Option<String>,

    /// Model for delegated sub-agents (the `agent` tool), as `provider://model` or
    /// a bare id (the main agent's provider, a cheaper model — Opus main + Sonnet
    /// subs). Defaults to the main model.
    #[arg(
        long = "subagent-model",
        global = true,
        value_name = "PROVIDER://MODEL|MODEL"
    )]
    subagent_model: Option<String>,

    /// Run the main agent AS a named agent (a built-in like `explore`/`plan`, a
    /// discovered `.claude`/`.opencode`/`.hrdr` agent file, or a `[[subagent]]`):
    /// adopt its system prompt, tool scope, model, and knobs.
    #[arg(long = "agent", global = true, value_name = "NAME")]
    agent: Option<String>,

    /// Override the base memory directory (default `<XDG data>/memory`) — point
    /// hrdr at another tool's memory store. `projects/<cwd>/` + `global/` still
    /// apply beneath it.
    #[arg(long = "memory-dir", global = true, value_name = "DIR")]
    memory_dir: Option<std::path::PathBuf>,

    /// Auto-compact on/off toggle (the trigger point is set by
    /// --compaction-reserved). Accepts `true`/`false` and, for backward
    /// compatibility, the old fractional spelling (`0.85` → on, `0` → off).
    #[arg(long, global = true)]
    auto_compact: Option<String>,

    /// Where proactive compaction fires: a share of the model's context window
    /// (`50%`) or an absolute token count (`100000`). Unset leaves the configured
    /// value in force, or the context-full trigger when none is set.
    #[arg(
        long = "auto-compact-size",
        global = true,
        value_name = "PERCENT|TOKENS"
    )]
    auto_compact_size: Option<String>,

    /// Tokens reserved below the context window before auto-compaction fires
    /// (default 16384); compaction triggers at context_window − this.
    #[arg(long, global = true)]
    compaction_reserved: Option<u32>,

    /// Most read-only sub-agents that may run at once (default 2).
    #[arg(long, global = true, value_name = "N")]
    max_readonly_subagents: Option<usize>,

    /// Most write-capable sub-agents that may run at once (default 1) — they
    /// share the working tree, so interleaved edits race.
    #[arg(long, global = true, value_name = "N")]
    max_write_subagents: Option<usize>,

    /// Filesystem confinement for this session: `write` (the default — reads
    /// unrestricted, writes confined to the working directory, temp/scratch,
    /// tool output and the package-manager caches), `read` (what read-only
    /// agents get: reads unrestricted, writes refused everywhere), `jail`
    /// (read-only tools only — no shell, no network, reads confined to the
    /// working directory; for auditing code you do not trust, and only a
    /// read-only agent can run under it, so a write-capable session floors at
    /// `write` and says so), or `none`, also spelled `yolo` (no confinement).
    #[arg(long, global = true, value_name = "write|read|jail|none")]
    sandbox: Option<String>,

    /// Extra directory the agent may write to; repeat for more than one.
    ///
    /// The "repeat" is load-bearing documentation, not a stylistic note: this is
    /// the only place a user learns the flag can be given twice, and
    /// `--sandbox-writable-root <PATH>` on its own reads as accepting exactly one.
    /// It is repeatable rather than multi-valued because `hrdr` has a greedy
    /// trailing positional for the startup command — a space-separated list would
    /// swallow it — and because comma-splitting makes a directory named `foo,bar`
    /// unrepresentable.
    ///
    /// Appends to the built-in package-manager caches and to
    /// `sandbox_writable_roots` in config; it never replaces them, or using it to
    /// add one path would silently break `cargo build`.
    #[arg(
        long = "sandbox-writable-root",
        global = true,
        value_name = "PATH",
        action = clap::ArgAction::Append
    )]
    sandbox_writable_root: Vec<std::path::PathBuf>,

    /// Run without filesystem confinement (alias for `--sandbox none`).
    #[arg(long = "no-sandbox", global = true, conflicts_with = "sandbox")]
    no_sandbox: bool,

    /// Run without filesystem confinement (alias for `--sandbox none`).
    #[arg(
        long = "yolo",
        global = true,
        conflicts_with_all = ["sandbox", "no_sandbox"]
    )]
    yolo: bool,

    /// Prompt caching: off, on, or auto (default; on for remote endpoints).
    #[arg(long = "prompt-cache", global = true, value_name = "off|on|auto")]
    prompt_cache: Option<String>,

    /// TCP socket address for the opportunistic remote peer listener (e.g.
    /// `0.0.0.0:9876` or `127.0.0.1:9876`). Default: off (`$HRDR_PEER_LISTEN_ADDR`).
    #[arg(long = "peer-listen-addr", global = true, value_name = "ADDR")]
    peer_listen_addr: Option<std::net::SocketAddr>,

    /// Connect this session to the configured `[hub]` remote-control server on
    /// startup (`$HRDR_REMOTE_CONTROL`). Opt-in; off by default.
    #[arg(long = "remote-control", global = true)]
    remote_control: bool,

    /// Don't auto-resume the most recent session for the working directory.
    #[arg(long = "no-auto-resume", global = true)]
    no_auto_resume: bool,

    /// Don't ring the terminal bell when a turn finishes.
    #[arg(long = "no-bell", global = true)]
    no_bell: bool,

    /// Show the model's reasoning blocks in full (default: folded behind summaries).
    #[arg(long, global = true)]
    thinking: bool,

    /// Icon set for the TUI: nerd (default), unicode, or ascii.
    #[arg(long, global = true)]
    icons: Option<String>,

    /// Glyph set for the whole TUI: auto (default; detect from the locale and
    /// TERM), unicode, or ascii.
    #[arg(long = "glyph-mode", global = true, value_name = "MODE")]
    glyph_mode: Option<String>,

    // The headless stderr chrome keeps its own `colour_stderr()` policy and
    // never reads this knob: `--color` is the TUI's.
    /// Colour depth for the TUI: auto (default; detect from
    /// NO_COLOR/COLORTERM/WT_SESSION/TERM), always, 256, 16, or never.
    #[arg(long, global = true, value_name = "DEPTH")]
    color: Option<String>,

    /// Status-bar mode: none, truncate (default), or wrap.
    #[arg(long, global = true)]
    statusbar: Option<String>,

    /// Status-bar renderer: hudr (default, the embedded hudr bar) or native
    /// (the built-in section layout).
    #[arg(long = "statusbar-renderer", global = true, value_name = "RENDERER")]
    statusbar_renderer: Option<String>,

    /// Shell command whose stdout replaces the status bar: it receives the
    /// session's JSON state on stdin and prints one ANSI line (`hudr`).
    #[arg(long = "statusline-command", global = true, value_name = "COMMAND")]
    statusline_command: Option<String>,

    /// Seconds between status-line command runs while a turn is in flight
    /// (default 1; 0 = refresh on events only).
    #[arg(long = "statusline-interval-secs", global = true, value_name = "SECS")]
    statusline_interval_secs: Option<u64>,

    /// Turns a completed TODO item stays visible before it's pruned (default 5).
    #[arg(long, global = true)]
    todo_ttl: Option<u64>,

    /// Active TODO rows before the more row (config `todo_panel_max_items`).
    #[arg(long, global = true)]
    todo_panel_max_items: Option<u16>,

    #[command(flatten)]
    retention: RetentionCliArgs,

    /// Print shell completions to stdout and exit
    #[arg(long, value_enum, value_name = "SHELL", hide = true)]
    completions: Option<CompletionShell>,

    /// Print the man page (troff) to stdout and exit
    #[arg(long, hide = true)]
    man: bool,

    #[command(subcommand)]
    command: Option<Command>,

    /// A command to run in the TUI as soon as it starts, exactly as if you had
    /// typed it into the input box: a slash command (`hrdr /new`, `hrdr /model`),
    /// a command (`hrdr :review src/lib.rs`), a shell escape (`hrdr '!git status'`),
    /// or a plain message to open the session with. Put flags *before* it — every
    /// word after it is part of the command.
    #[arg(trailing_var_arg = true, value_name = "COMMAND")]
    input: Vec<String>,
}

#[derive(clap::Args, Debug, Clone, Copy, Default)]
struct RetentionCliArgs {
    /// Compress a session file idle longer than this many seconds (0 disables;
    /// default one week).
    #[arg(long, global = true)]
    retention_session_compress_after: Option<u64>,

    /// Purge an eligible session idle longer than this many seconds (0
    /// disables; default one month).
    #[arg(long, global = true)]
    retention_session_purge_after: Option<u64>,

    /// Compress a sub-agent transcript older than this many seconds (0
    /// disables; default one day).
    #[arg(long, global = true)]
    retention_subagent_compress_after: Option<u64>,

    /// Purge a sub-agent transcript older than this many seconds (0 disables;
    /// default one week).
    #[arg(long, global = true)]
    retention_subagent_purge_after: Option<u64>,

    /// Keep a finished background command's row visible in `/background` for
    /// this many seconds (0 keeps it until the process ends; default one week).
    #[arg(long, global = true)]
    retention_command_purge_after: Option<u64>,

    /// Wall-clock seconds after launch before the first background retention
    /// sweep (0 = immediate; default 600).
    #[arg(long, global = true)]
    retention_sweep_start_after: Option<u64>,

    /// Wall-clock seconds without user input to count as idle for background
    /// retention sweeps (0 disables idle grace; default 120).
    #[arg(long, global = true)]
    retention_sweep_idle_after: Option<u64>,

    /// Wall-clock seconds between background retention sweep re-checks (0
    /// disables background sweep; default 3600).
    #[arg(long, global = true)]
    retention_sweep_interval: Option<u64>,

    /// Whether retention purges user-named sessions (`true`/`false`; default
    /// `false`).
    #[arg(long, global = true)]
    retention_purge_named_sessions: Option<bool>,

    /// Always keep the N most recently updated sessions regardless of age (0
    /// disables the floor; default 10).
    #[arg(long, global = true)]
    retention_keep_recent: Option<usize>,
}

impl RetentionCliArgs {
    /// Apply retention CLI flags onto `config`.
    fn apply(self, config: &mut AgentConfig) {
        if let Some(n) = self.retention_session_compress_after {
            config.retention_session_compress_after = Some(n);
        }
        if let Some(n) = self.retention_session_purge_after {
            config.retention_session_purge_after = Some(n);
        }
        if let Some(n) = self.retention_subagent_compress_after {
            config.retention_subagent_compress_after = Some(n);
        }
        if let Some(n) = self.retention_subagent_purge_after {
            config.retention_subagent_purge_after = Some(n);
        }
        if let Some(n) = self.retention_command_purge_after {
            config.retention_command_purge_after = Some(n);
        }
        if let Some(n) = self.retention_sweep_start_after {
            config.retention_sweep_start_after = Some(n);
        }
        if let Some(n) = self.retention_sweep_idle_after {
            config.retention_sweep_idle_after = Some(n);
        }
        if let Some(n) = self.retention_sweep_interval {
            config.retention_sweep_interval = Some(n);
        }
        if let Some(b) = self.retention_purge_named_sessions {
            config.retention_purge_named_sessions = b;
        }
        if let Some(n) = self.retention_keep_recent {
            config.retention_keep_recent = n;
        }
    }
}

/// Capture every CLI display/UI flag into [`hrdr_app::UiLaunchOverrides`] so
/// startup and runtime config reloads apply the exact same set through
/// [`hrdr_app::UiLaunchOverrides::apply`].
fn ui_launch_overrides(cli: &Cli) -> hrdr_app::UiLaunchOverrides {
    hrdr_app::UiLaunchOverrides {
        vim_mode: cli.vim.then_some(true),
        theme: cli.theme.clone(),
        auto_resume: cli.no_auto_resume.then_some(false),
        bell: cli.no_bell.then_some(false),
        thinking: cli.thinking.then_some(true),
        icons: cli.icons.clone(),
        glyph_mode: cli.glyph_mode.clone(),
        color: cli.color.clone(),
        statusbar: cli.statusbar.clone(),
        statusbar_renderer: cli.statusbar_renderer.clone(),
        // An empty command clears the config file's value: `--statusline-command ''`
        // is how you get the built-in bar back without editing the file.
        statusline_command: cli.statusline_command.clone(),
        statusline_interval_secs: cli.statusline_interval_secs,
        todo_ttl: cli.todo_ttl,
        todo_panel_max_items: cli.todo_panel_max_items,
    }
}

/// Apply the UI flags onto `ui`, returning the captured launch overrides (to
/// preserve them across config hot-reloads) alongside any warnings about the
/// values they carry.
///
/// Every display knob lives in [`hrdr_app::UiConfig`], not `AgentConfig`, and a
/// flag lands *after* `UiConfig::load_diagnosed`, whose `validate` has already
/// run over the file and the environment — so a flag's typo would otherwise be
/// the one config value nothing reports. The caller adds these warnings to
/// `config_warnings`, which reaches the headless paths' stderr; the TUI's
/// startup notice validates the flag-applied `UiConfig` it is already handed
/// (`hrdr_app::startup_config_warning`), so a flag's typo is reported there too.
fn apply_ui_flags(
    ui: &mut hrdr_app::UiConfig,
    cli: &Cli,
) -> (hrdr_app::UiLaunchOverrides, Vec<String>) {
    let overrides = ui_launch_overrides(cli);
    overrides.apply(ui);
    // `from_config` trims and lowercases; `validate` accepts the same
    // spellings, so an uppercase flag is silent and only a real typo warns.
    //
    // The probe is a copy of the resolved config, so a setting `validate` grows
    // a check for later is covered here without a second field list to keep in
    // step, with every field a flag sets overwritten by the flag's own value (or
    // cleared when the flag is absent). Re-validating the merged result instead
    // would report the file's and the environment's typos a second time; the
    // one hole that leaves is a validated setting with no flag of its own, which
    // would be checked from the loaded value here and has to be cleared below
    // when it appears.
    let warnings = hrdr_app::UiConfig {
        icons: overrides.icons.clone(),
        glyph_mode: overrides.glyph_mode.clone(),
        color: overrides.color.clone(),
        statusbar: overrides.statusbar.clone(),
        statusbar_renderer: overrides.statusbar_renderer.clone(),
        ..ui.clone()
    }
    .validate();
    (overrides, warnings)
}

/// Shells `--completions` can generate for: clap_complete's five core shells
/// plus nushell (separate generator crate). Mirrors gpur's packaging helpers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum CompletionShell {
    Bash,
    Zsh,
    Fish,
    Powershell,
    Elvish,
    Nushell,
}

impl CompletionShell {
    fn generate(self, cmd: &mut clap::Command) {
        use clap_complete::Shell;
        let out = &mut std::io::stdout();
        let shell = match self {
            CompletionShell::Bash => Shell::Bash,
            CompletionShell::Zsh => Shell::Zsh,
            CompletionShell::Fish => Shell::Fish,
            CompletionShell::Powershell => Shell::PowerShell,
            CompletionShell::Elvish => Shell::Elvish,
            // Nushell is a different generator crate, so it generates separately.
            CompletionShell::Nushell => {
                clap_complete::generate(clap_complete_nushell::Nushell, cmd, "hrdr", out);
                return;
            }
        };
        clap_complete::generate(shell, cmd, "hrdr", out)
    }
}

#[derive(Subcommand)]
enum Command {
    /// Run a single task to completion headlessly, streaming output to stdout.
    #[command(after_help = run_exit_help())]
    Run {
        /// Emit newline-delimited JSON events on stdout (for scripting/CI).
        #[arg(long)]
        json: bool,
        /// Suppress the tool/usage chrome on stderr; print only the reply text.
        #[arg(long)]
        quiet: bool,
        /// Override the tool-round budget for this run.
        #[arg(long, value_name = "N")]
        max_steps: Option<usize>,
        /// Stop before the next model call once the estimated session spend
        /// (USD, incl. sub-agents; priced from the models.dev catalog)
        /// reaches this cap.
        #[arg(long, value_name = "USD")]
        max_cost: Option<f64>,
        /// Let a `--max-cost` run proceed on an unpriced (local/uncatalogued)
        /// model: those calls run uncounted while priced usage is still capped.
        /// The reported total is then a floor ("≥ $X"). A harmless no-op without
        /// `--max-cost`.
        #[arg(long)]
        allow_unpriced: bool,
        /// The task prompt (all trailing words are joined).
        #[arg(trailing_var_arg = true, required = true)]
        prompt: Vec<String>,
    },
    /// List available models, as `provider://model`, across every provider this
    /// machine is set up for.
    Models,
    /// Run the central remote-control hub server (`Noise IK` node listener +
    /// HTTP/SSE client API).
    Hub(hub_cli::HubArgs),
    /// Cross-harness peer messaging helpers and stdio MCP adapter (internal).
    #[command(name = "__peer", hide = true)]
    Peer(peer_cli::PeerArgs),
}

/// The identity this process runs on, from the sources that can name it.
///
/// `specs` are the `ModelSpec`s the sources named, **lowest precedence first**
/// (config.toml, `$HRDR_MODEL`, `--model`), each applied onto what the layer below
/// settled — so a bare model id always means "that model, on the provider already in
/// effect", whichever layer wrote it.
///
/// The provider in effect *before any of them* is the store's last-used identity: what
/// the user last switched to interactively (the `/model` picker, `/login`). That is the
/// launch fallback.
///
/// **THE INTERACTIVE POLICY** for a `provider://` spec (`hrdr --model 'openai://'`,
/// `model = "openai://"`) lives here too: [`hrdr_agent::model_for_provider_in`] — the
/// model you last used on THAT provider, else the one it declares, else an error naming
/// the fix. This is the launch edge, where "carry on with what I was using" is precisely
/// what the user means.
///
/// A delegation never gets this policy (see `strict_spec_ref` in `hrdr-agent`): a `task`
/// must resolve identically on every machine and in CI, so it reads no store — which is
/// why `ModelSpec::apply` refuses to answer for `ProviderOnly` at all, and each caller
/// has to say which policy it wants.
fn settle_identity(
    store: &hrdr_agent::LastModels,
    specs: &[hrdr_agent::ModelSpec],
    config: &AgentConfig,
) -> Result<hrdr_agent::ModelRef> {
    let mut identity = store.last.clone().unwrap_or_else(|| {
        hrdr_agent::DEFAULT_MODEL_REF
            .parse()
            .expect("a valid default identity")
    });
    for spec in specs {
        identity = match spec.apply(&identity) {
            Some(r) => r,
            // `provider://` — the interactive chain answers, or nobody does.
            None => {
                let provider = spec.provider().expect("ProviderOnly names a provider");
                hrdr_agent::model_for_provider_in(store, provider, config)?
            }
        };
    }
    Ok(identity)
}

/// The startup gate: **refuse what we KNOW is wrong, warn about what looks wrong.**
///
/// Two questions, asked of the settled identity, in the order they can be
/// answered:
///
/// 1. **Is the model real?** ([`hrdr_agent::validate_identity`], then
///    [`hrdr_agent::confirm_identity`]) — the ChatGPT account catalog is the account's
///    own entitlement list, and the only thing allowed to refuse. A *cached* copy of
///    it may only prove PRESENCE (an entitlement list grows, so a stale absence proves
///    nothing) — so an absence is confirmed against a freshly fetched list before
///    anyone is refused, and a fetch that fails warns instead of blocking. models.dev
///    lags every release, so its silence is only ever a warning. Network-free unless
///    hrdr is about to refuse.
/// 2. **Does `default` still mean anything here?**
///    ([`hrdr_agent::validate_placeholder_model`]) — it is a placeholder for "whatever
///    you are serving", true only of a server with nothing to name. This is the one
///    question that needs the wire, and it is asked only when the model IS `default`,
///    so no other run pays for it. A failed probe FAILS OPEN: refusing a session over
///    a network blip would be hostile, and the unreachable-endpoint warning covers it.
///
/// `Err` is classified ([`StartupFailure`]): the ChatGPT entitlement refusal may be
/// recovered from by launch — ask interactively, or pick deterministically when
/// headless, and `hrdr models` only warns — while everything else exits non-zero.
/// Warnings go to stderr, as the missing-key notice already does.
///
/// `listing` is `hrdr models` — the command whose entire job is to answer "what may I
/// name?". Refusing it for not having named one would be a closed loop, so it is
/// exempt from (2) alone; the identity checks still run, and a refusal among them is
/// a warning here rather than an exit (see [`plan_startup_failure`]).
async fn startup_checks(config: &AgentConfig, listing: bool) -> Result<(), StartupFailure> {
    // Apply the auth-derived endpoint switch (reads the OAuth store) so a
    // keyless built-in `openai` with a stored OAuth credential validates and
    // probes against the Codex endpoint — not `api.openai.com`, which would
    // spuriously warn "no credential" and probe the wrong host.
    let resolved = hrdr_agent::oauth_derived(hrdr_agent::ResolvedModel::from_config(config));
    let verdict = hrdr_agent::validate_identity(&resolved, config);
    // Whatever the NETWORK-FREE pass already knew, `Agent::new` re-derives and shows
    // in the session itself (a stderr line is invisible under a TUI). Print only what
    // the confirmation step adds on top of it, so the two don't say the same thing
    // twice; `confirm_identity` passes a `Known` verdict straight through, so this is
    // exactly the set the agent will surface.
    let already_known = match &verdict {
        hrdr_agent::Identity::Known(w) => w.clone(),
        hrdr_agent::Identity::Unconfirmed(_) => Vec::new(),
    };
    for w in hrdr_agent::confirm_identity(verdict)
        .await
        .map_err(StartupFailure::classify)?
    {
        if !already_known.contains(&w) {
            eprintln!("{w}");
        }
    }
    if !listing
        && !resolved.is_acp()
        && resolved.reference().model() == hrdr_agent::PLACEHOLDER_MODEL
    {
        let probe = hrdr_llm::Client::new(
            resolved.base_url().to_string(),
            resolved.api_key().map(str::to_string),
            hrdr_agent::PLACEHOLDER_MODEL.to_string(),
        );
        // Same 3s budget as the context-window probe: a firewall-DROPped endpoint
        // must not hold startup open, and a timeout is simply "we cannot know".
        let advertised = tokio::time::timeout(Duration::from_secs(3), probe.list_models())
            .await
            .ok()
            .and_then(Result::ok);
        hrdr_agent::validate_placeholder_model(resolved.reference(), advertised.as_deref())
            .map_err(StartupFailure::Other)?;
    }
    Ok(())
}

/// Why [`startup_checks`] refused to start, split by what launch may do next.
enum StartupFailure {
    /// The ChatGPT entitlement refusal ([`hrdr_agent::NotEntitled`]) — the one
    /// failure [`hrdr_agent::confirm_identity`] produces today, and the one a stale
    /// launch identity produces. Carried typed, so recovery never has to match
    /// message text. A revoked key or a model-level `403` on any other provider is
    /// NOT detected here (see `docs/backlog.md`).
    Access(hrdr_agent::NotEntitled),
    /// A transient, placeholder, or unknown failure — keep today's fatal exit.
    Other(anyhow::Error),
}

impl StartupFailure {
    /// Classify a confirmation error: the entitlement refusal is the typed
    /// [`hrdr_agent::NotEntitled`]; everything else stays fatal.
    fn classify(error: anyhow::Error) -> Self {
        match error.downcast::<hrdr_agent::NotEntitled>() {
            Ok(denied) => Self::Access(denied),
            Err(other) => Self::Other(other),
        }
    }
}

/// What launch does after [`startup_checks`] fails.
#[derive(Debug)]
enum StartupPlan {
    /// `hrdr models`: say what is wrong and keep going. The listing exists to help
    /// someone PICK a model, so refusing it for having named a stale one is the
    /// closed loop it was already exempted from; it substitutes nothing, so the
    /// list it prints is exactly the one it would have printed.
    Warn(String),
    /// Someone is at the keyboard: explain, then open the picker on the refused
    /// provider. `refused` is the identity that was refused, so the TUI can tell
    /// whether the session still runs it.
    Ask {
        refused: hrdr_agent::ModelRef,
        notice: String,
    },
    /// Nobody can answer: continue deterministically on `reference`, and say so.
    Headless {
        reference: hrdr_agent::ModelRef,
        notice: String,
    },
    /// Nothing safe to do: print it and exit non-zero.
    Exit(anyhow::Error),
}

/// The decision [`startup_checks`]' failure leads to — pure, so the table is
/// testable without a terminal, a network, or process exit.
fn plan_startup_failure(
    failure: StartupFailure,
    listing: bool,
    interactive: bool,
    deliberate: bool,
) -> StartupPlan {
    let denied = match failure {
        StartupFailure::Access(denied) => denied,
        // A transient or placeholder failure is not "you picked a model you cannot
        // run", and recovery has nothing to offer: keep today's fatal exit.
        StartupFailure::Other(e) => return StartupPlan::Exit(e),
    };
    if listing {
        // A CLI listing has no `/model` command: name what was refused and how to
        // change it from here (`hrdr models` itself is the picker).
        return StartupPlan::Warn(format!(
            "model '{}://{}' is not entitled on this account — pass --model, or set `model` in the config file",
            denied.provider, denied.model
        ));
    }
    match hrdr_app::recover_refused(&denied, interactive, deliberate) {
        Some(hrdr_app::Recovery::Ask { refused, notice }) => StartupPlan::Ask { refused, notice },
        Some(hrdr_app::Recovery::Headless { reference, notice }) => {
            StartupPlan::Headless { reference, notice }
        }
        None => StartupPlan::Exit(denied.into()),
    }
}

#[cfg(test)]
mod refused_model_tests {
    use super::*;

    fn denied() -> hrdr_agent::NotEntitled {
        hrdr_agent::NotEntitled {
            provider: "openai".to_string(),
            model: "gpt-4o".to_string(),
            entitled: vec!["gpt-5.5".to_string(), "gpt-5.5-codex".to_string()],
        }
    }

    /// The typed split: a fresh entitlement refusal is the access failure launch
    /// may recover from; anything else (a transient fetch failure never reaches
    /// here — it warns and carries on) stays fatal.
    #[test]
    fn classification_splits_access_from_other() {
        assert!(matches!(
            StartupFailure::classify(denied().into()),
            StartupFailure::Access(d) if d.model == "gpt-4o"
        ));
        assert!(matches!(
            StartupFailure::classify(anyhow::anyhow!("connection reset")),
            StartupFailure::Other(_)
        ));
    }

    /// `hrdr models` warns instead of refusing: it exists to answer "what may I
    /// name?", and exiting for having named a model it can tell you about is the
    /// closed loop this exemption exists to break. Nothing is substituted, so the
    /// printed list is untouched.
    #[test]
    fn the_models_listing_warns_instead_of_refusing() {
        match plan_startup_failure(StartupFailure::Access(denied()), true, false, false) {
            StartupPlan::Warn(notice) => {
                assert!(notice.contains("gpt-4o"), "names it: {notice}");
                assert!(notice.contains("openai://gpt-4o"), "names them: {notice}");
                assert!(notice.contains("not entitled"), "and why: {notice}");
                assert!(notice.contains("--model"), "and how to fix it: {notice}");
                assert!(
                    !notice.contains("/model"),
                    "a CLI listing must not point at a TUI command: {notice}"
                );
            }
            other => panic!("a listing must warn, not choose or exit: {other:?}"),
        }
        // A failure a listing cannot describe is still fatal, as before.
        assert!(matches!(
            plan_startup_failure(
                StartupFailure::Other(anyhow::anyhow!("boom")),
                true,
                false,
                false
            ),
            StartupPlan::Exit(_)
        ));
    }

    /// With a person at the keyboard the plan is a question, not a choice, and it
    /// carries the identity that failed so nothing later acts on a launch default
    /// the session has since left.
    #[test]
    fn an_interactive_refusal_asks_on_the_identity_that_failed() {
        match plan_startup_failure(StartupFailure::Access(denied()), false, true, false) {
            StartupPlan::Ask { refused, notice } => {
                assert_eq!(refused.to_string(), "openai://gpt-4o");
                assert!(notice.contains("openai://gpt-4o"), "{notice}");
                assert!(notice.contains("pick a model"), "{notice}");
            }
            other => panic!("expected the picker: {other:?}"),
        }
    }

    /// Headless launch recovers deterministically, and only a deliberate identity
    /// or an empty entitlement list keeps the fatal error.
    #[test]
    fn a_headless_refusal_continues_on_the_first_entitled_model() {
        match plan_startup_failure(StartupFailure::Access(denied()), false, false, false) {
            StartupPlan::Headless { reference, notice } => {
                assert_eq!(reference.to_string(), "openai://gpt-5.5");
                assert!(notice.contains("openai://gpt-5.5"), "{notice}");
            }
            other => panic!("expected a deterministic pick: {other:?}"),
        }
        assert!(matches!(
            plan_startup_failure(StartupFailure::Access(denied()), false, false, true),
            StartupPlan::Exit(_)
        ));
        let only_refused = hrdr_agent::NotEntitled {
            entitled: vec!["gpt-4o".to_string()],
            ..denied()
        };
        assert!(matches!(
            plan_startup_failure(StartupFailure::Access(only_refused), false, false, false),
            StartupPlan::Exit(_)
        ));
    }
}

/// The Windows sandbox wrapper: `hrdr __sandbox-exec -- <program> <args…>`.
///
/// Lowers this process to Low integrity and runs the rest of the argv, so every
/// descendant inherits the confinement. Intercepted before `Cli::parse` because
/// it is not a user-facing command and clap must never see it.
///
/// Returns `None` when this is an ordinary invocation. Any failure to confine is
/// fatal: running the command unconfined while the backend reports itself active
/// is the one outcome worse than having no backend at all.
#[cfg(windows)]
fn run_sandbox_exec_wrapper() -> Option<Result<i32>> {
    // Scoped to this function: `main.rs` imports only `anyhow::Result`, and a
    // top-level `use` would be an unused import on every non-Windows build.
    use anyhow::Context as _;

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

#[tokio::main]
async fn main() -> std::process::ExitCode {
    // Before anything else, including the tracing subscriber and clap: this
    // process may be a confinement wrapper rather than an hrdr session.
    #[cfg(windows)]
    if let Some(result) = run_sandbox_exec_wrapper() {
        // Exit here, with the child's own code: the wrapper must not fall through
        // into a session. `process::exit` keeps the full-width Windows code.
        std::process::exit(result.unwrap_or_else(|error| {
            print_error(&error);
            i32::from(run_exit::OTHER)
        }));
    }

    std::process::ExitCode::from(run_main().await)
}

async fn run_main() -> u8 {
    let cli = Cli::parse();
    let is_run = matches!(&cli.command, Some(Command::Run { .. }));
    let run_json = matches!(&cli.command, Some(Command::Run { json: true, .. }));

    // Diagnostics: the TUI owns the alternate screen, so its subscriber writes
    // to a rotated state-directory file (and the ring `/errors` reads) instead
    // of stderr. The headless commands keep the stderr sink unchanged; only the
    // ring is shared (`logging`).
    let _log_guard = logging::init(
        cli.command.is_none() && !cli.build_info && cli.completions.is_none() && !cli.man,
    );

    if cli.build_info {
        println!("version: {}", env!("CARGO_PKG_VERSION"));
        println!("commit: {}", env!("HRDR_BUILD_COMMIT"));
        println!("target: {}", env!("HRDR_BUILD_TARGET"));
        println!("source: {}", env!("HRDR_BUILD_SOURCE_STATE"));
        return 0;
    }

    // Packaging helpers (hidden): emit completions / man page and exit.
    if let Some(shell) = cli.completions {
        use clap::CommandFactory;
        shell.generate(&mut Cli::command());
        return 0;
    }
    if cli.man {
        use clap::CommandFactory;
        if let Err(error) = clap_mangen::Man::new(Cli::command()).render(&mut std::io::stdout()) {
            print_error(&error);
            return run_exit::OTHER;
        }
        return 0;
    }

    // Central remote-control hub (`hrdr hub`) and cross-harness peer messaging
    // subcommands (`hrdr __peer ...`) run without LLM provider setup.
    if let Some(Command::Hub(args)) = cli.command {
        return match hub_cli::run(args).await {
            Ok(()) => 0,
            Err(error) => {
                print_error(&error);
                run_exit::OTHER
            }
        };
    }
    if let Some(Command::Peer(args)) = cli.command {
        return match peer_cli::run(args).await {
            Ok(()) => 0,
            Err(error) => {
                print_error(&error);
                run_exit::OTHER
            }
        };
    }

    // A config still written in the old two-key form (`provider = …` beside
    // `model = …`) is refused outright: the pair could always disagree, and picking
    // one of a contradictory pair on the user's behalf is the whole class of bug
    // this design removes. Sessions migrate silently; config does not.
    if let Err(error) = hrdr_agent::check_config_compat() {
        if run_json {
            emit_run_json_error(RunExitClass::Config, &format!("{error:#}"));
        }
        eprintln!("{error}");
        return if is_run {
            run_exit::CONFIG
        } else {
            // Non-`run` refusals keep clap's usage code (2), as before.
            run_exit::USAGE
        };
    }

    // Precedence: CLI flag > env var > config file > built-in default. Display
    // knobs live in UiConfig (hrdr-app); model/endpoint/loop knobs in
    // AgentConfig (hrdr-agent) — both read the same config.toml + HRDR_* vars.
    let (mut config, config_diags) = AgentConfig::load_diagnosed();
    let (mut ui, ui_warnings) = hrdr_app::UiConfig::load_diagnosed();

    // Config-file values out of range or incompatible are hard errors, listed
    // together (accumulated, not first-error-wins) like the legacy-form refusal
    // above: refuse to start rather than silently substitute a default for a
    // value the user wrote. Env-var and UI-enum problems are warnings — carried
    // to `config_warnings` below and surfaced without stopping.
    if let Some(msg) = config_diags.error_message() {
        if run_json {
            emit_run_json_error(RunExitClass::Config, &msg);
        }
        eprintln!("{msg}");
        return if is_run {
            run_exit::CONFIG
        } else {
            // Non-`run` refusals keep clap's usage code (2), as before.
            run_exit::USAGE
        };
    }
    let mut config_warnings: Vec<String> = config_diags
        .warnings
        .into_iter()
        .chain(ui_warnings)
        .collect();
    // The display flags (`--icons`, `--glyph-mode`, `--color`, …) land in
    // `UiConfig` before anything reads it, and their unknown values join the
    // loader's warnings here: `validate` ran before any flag existed, so nothing
    // else would report them. This reaches the headless paths' stderr; the TUI's
    // startup notice validates the same flag-applied config, so it warns too.
    let (ui_overrides, ui_flag_warnings) = apply_ui_flags(&mut ui, &cli);
    config_warnings.extend(ui_flag_warnings);

    // ── The identity edge ───────────────────────────────────────────────────
    // config.toml, the environment and the CLI each name the model with ONE key —
    // `model = "provider://model"`, `$HRDR_MODEL`, `--model`. Each is a `ModelSpec`:
    // a `provider://model` names the whole identity, a bare id names a model on the
    // provider already in effect. They are layered here, lowest first, and what the
    // core sees is the one `ModelRef` they settle to.
    //
    // The provider "already in effect" at launch, when nothing above names one, is
    // the last-used identity (recorded by the `/model` picker and `/login`) — the
    // launch fallback, and the ONLY place startup consults that interactive store.
    // A delegation never does: it must resolve the same on every machine and in CI.
    let store = hrdr_agent::load_last_models();
    let cli_spec = match cli
        .model
        .as_deref()
        .map(str::parse::<hrdr_agent::ModelSpec>)
        .transpose()
    {
        Ok(spec) => spec,
        Err(error) => {
            let error = anyhow::anyhow!(
                "--model {}: {error}",
                cli.model.as_deref().unwrap_or_default()
            );
            return setup_failure(error, is_run, run_json);
        }
    };
    let named_specs = hrdr_agent::named_model_specs();
    let specs: Vec<hrdr_agent::ModelSpec> =
        named_specs.iter().chain(cli_spec.iter()).cloned().collect();
    // `$HRDR_MODEL` / config.toml settle the identity a NEW session starts on —
    // the default, not a pin — so auto-resume and `/resume` keep the session's
    // saved model. An explicit CLI `--model` still outranks startup auto-resume
    // (passed into `hrdr_tui::run` as `explicit_model`), while manual `/resume`
    // always adopts the selected session's model.
    let identity = match settle_identity(&store, &specs, &config) {
        Ok(identity) => identity,
        Err(error) => return setup_failure(error, is_run, run_json),
    };

    // The endpoint the identity's provider resolves to — its key, headers and
    // api-version with it. **The endpoint is a property of the provider**: it comes
    // from the built-in preset, or from the `[providers.<name>]` table that DEFINES
    // that provider, and from nowhere else. There is no flag, env var or free-floating
    // config key that can move a provider onto someone else's address — which is what
    // makes it impossible for a provider's API key to be sent to an endpoint that is
    // not its own. A server of your own is a provider you define.
    let name = identity.provider().as_str().to_string();
    let Some(p) = config.resolve_provider(&name) else {
        let error = anyhow::anyhow!(
            "unknown provider '{name}' (built-ins: {}; or define [providers.{name}] in config)",
            hrdr_agent::BUILTIN_PROVIDERS.join(", ")
        );
        return setup_failure(error, is_run, run_json);
    };
    config.base_url = p.base_url.clone();
    // Key precedence: inline > key_env var > credential saved by `/login`.
    // Unified readiness folds in trusted ChatGPT OAuth: a built-in ChatGPT login
    // with usable/refreshable credentials is `OAuth` (no key), so it must not draw
    // the missing-key warning. Only a genuinely unconfigured remote provider
    // (`Missing`) warns; the copy is unchanged. `_or_public` supplies Zen's
    // anonymous key when nothing else resolves, so a logged-out session can still
    // run its free models — `auth_state` stays `Anonymous` rather than `Key`, so
    // the picker knows to narrow to those.
    let auth_state = hrdr_agent::provider_auth_state(&name, &p, None, None);
    if let Some(key) = hrdr_agent::resolve_api_key_or_public(&name, &p, None, None) {
        config.api_key = Some(key);
    } else if config.api_key.is_none() && auth_state == hrdr_agent::ProviderAuthState::Missing {
        let env = p.key_env.as_deref().unwrap_or("HRDR_API_KEY");
        eprintln!("hrdr: provider '{name}' needs an API key — set ${env}, or run /login");
    }
    // Surface when the key hrdr will use comes from the environment — a stray
    // `OPENAI_API_KEY` silently overriding a `/login` credential should be
    // visible, not mysterious.
    if let Some(var) = hrdr_agent::api_key_env_source(&p) {
        eprintln!(
            "hrdr: using the API key from ${var} (environment) for '{name}' — overrides any /login credential"
        );
    }
    // Stamp the provider's flat preset — EXCEPT for the Codex endpoint, whose preset
    // is only right for its default model (gpt-5.5 = 272k) and would over-state a
    // smaller entitled model (a 128k codex model). Codex is resolved per-model below,
    // once the final model is known.
    if config.context_window.is_none() && p.base_url != hrdr_agent::CHATGPT_CODEX_BASE_URL {
        config.context_window = p.context_window;
    }
    config.headers = p.headers.into_iter().collect();
    config.api_version = p.api_version;
    let remote_provider = p.remote;

    config.model = identity;
    let mut launch_overrides = hrdr_app::LaunchOverrides {
        ui: ui_overrides,
        ..Default::default()
    };
    if let Some(e) = cli.effort {
        config.effort = Some(e);
        launch_overrides.agent.effort = config.effort.clone();
    }
    if let Some(m) = cli.subagent_model {
        match m.parse() {
            Ok(spec) => config.subagent_model = Some(spec),
            Err(error) => {
                let error = anyhow::anyhow!("--subagent-model {m}: {error}");
                return setup_failure(error, is_run, run_json);
            }
        }
    }
    if let Some(d) = cli.memory_dir {
        config.memory_dir = Some(d);
    }
    // `--agent NAME`: run the main loop AS that agent — adopt its prompt, tool
    // scope, model/provider, and knobs. Resolved from the same set as the `task`
    // tool (built-ins + discovered files + config), applied onto the main config
    // (delegation + MCP are kept, unlike a delegated sub-agent).
    // An `--agent` profile that carries its own model pins the identity just as
    // `--model` does: a deliberate choice, never recovered from.
    let mut agent_pins_model = false;
    if let Some(name) = cli.agent.as_deref() {
        let profiles = match hrdr_agent::resolve_agent_profiles(&config) {
            Ok(profiles) => profiles,
            Err(error) => return setup_failure(error, is_run, run_json),
        };
        let Some(profile) = profiles
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(name.trim()))
        else {
            let names: Vec<&str> = profiles.iter().map(|p| p.name.as_str()).collect();
            let error =
                anyhow::anyhow!("unknown --agent '{name}' (available: {})", names.join(", "));
            return setup_failure(error, is_run, run_json);
        };
        agent_pins_model = profile.model.is_some();
        config = match hrdr_agent::config_for_agent_profile(&config, profile) {
            Ok(config) => config,
            Err(error) => return setup_failure(error, is_run, run_json),
        };
    }
    if let Some(b) = cli.auto_compact.as_deref() {
        match hrdr_agent::parse_toggle_or_num(b) {
            Some(b) => {
                config.auto_compact = b;
                launch_overrides.agent.auto_compact = Some(b);
            }
            // A mistyped `--auto-compact` is never dropped silently — the
            // failure mode is compaction left ON for a user who meant to
            // disable it. The `$HRDR_AUTO_COMPACT` env path warns through
            // `env_warning`; the flag mirrors the `--sandbox` arm below.
            None => eprintln!(
                "warning: --auto-compact: {:?} is not a boolean or a number (> 0 = on) — \
                 keeping {}",
                b, config.auto_compact
            ),
        }
    }
    if let Some(s) = cli.auto_compact_size.as_deref() {
        // Same rule as the config file and env: a value the agent cannot use is
        // reported and the current setting kept, never dropped silently.
        let current = config
            .auto_compact_size
            .map(hrdr_agent::AutoCompactSize::as_str)
            .unwrap_or_else(|| "unset".to_string());
        match hrdr_agent::AutoCompactSize::parse(s) {
            Ok(size) => {
                let floor = hrdr_agent::auto_compact_floor(config.preserve_recent_tokens);
                match size {
                    hrdr_agent::AutoCompactSize::Tokens(tokens) if tokens < floor => eprintln!(
                        "warning: --auto-compact-size: resolves to {tokens} tokens, below the \
                         {floor}-token minimum (preserve_recent_tokens = {}); must be at least \
                         {floor} — keeping {current}",
                        config.preserve_recent_tokens
                    ),
                    _ => {
                        config.auto_compact_size = Some(size);
                        launch_overrides.agent.auto_compact_size = Some(size);
                    }
                }
            }
            Err(reason) => {
                eprintln!("warning: --auto-compact-size: {reason} — keeping {current}");
            }
        }
    }
    if let Some(n) = cli.compaction_reserved {
        config.compaction_reserved = n;
        launch_overrides.agent.compaction_reserved = Some(n);
    }
    if let Some(n) = cli.max_readonly_subagents {
        config.max_readonly_subagents = n;
    }
    if let Some(n) = cli.max_write_subagents {
        config.max_write_subagents = n;
    }
    // Unlike the neighbours above, a mistyped sandbox mode is never dropped
    // silently: quietly running unconfined is the failure this flag exists to
    // prevent.
    if let Some(s) = cli.sandbox.as_deref() {
        match s.parse::<hrdr_tools::SandboxMode>() {
            Ok(m) => config.sandbox = m,
            Err(e) => eprintln!("warning: --sandbox: {e} — keeping {}", config.sandbox),
        }
    }
    // `--no-sandbox` and `--yolo` are the same switch under two names, both
    // exclusive with `--sandbox`, so order between them cannot matter.
    if cli.no_sandbox || cli.yolo {
        config.sandbox = hrdr_tools::SandboxMode::None;
    }
    // Appended, never assigned: config's own list stays, and both sit on top of
    // the built-in package-manager caches (`package_cache_roots`). A flag that
    // replaced them would make "allow one extra path" silently mean "and take
    // away every dependency cache".
    config
        .sandbox_writable_roots
        .extend(cli.sandbox_writable_root);
    if let Some(p) = cli.prompt_cache {
        config.prompt_cache = Some(p);
    }
    if let Some(addr) = cli.peer_listen_addr {
        config.peer_listen_addr = Some(addr.to_string());
    }
    if cli.remote_control {
        config.hub.auto_connect = true;
    }
    cli.retention.apply(&mut config);

    if remote_provider && config.has_default_model() {
        eprintln!(
            "hrdr: set a model with --model (run `hrdr models` to list this provider's models)"
        );
    }

    // ── Is the settled identity real? ───────────────────────────────────────
    // The identity is final here — every layer has spoken, `--agent` included — so
    // this is the first and only moment it can be checked as a whole. Everything
    // below is network-free except the one `default` probe, and nothing below
    // consults the interactive last-used store: validation is store-free, so a
    // `hrdr run` in CI validates exactly what it will send.
    let listing = matches!(cli.command, Some(Command::Models));
    // Only a bare `hrdr` has someone at the keyboard to answer a picker; every
    // subcommand is headless and must choose deterministically (or keep the
    // fatal error).
    let interactive = cli.command.is_none();
    let mut refused_startup = None;
    if let Err(e) = startup_checks(&config, listing).await {
        let deliberate = cli.model.is_some() || agent_pins_model;
        match plan_startup_failure(e, listing, interactive, deliberate) {
            // `hrdr models` keeps listing on the model it was asked about.
            StartupPlan::Warn(notice) => eprintln!("hrdr: {notice}"),
            // A person is at the keyboard: say why, then let them choose. Until
            // they pick, the session stays on the refused identity — hrdr never
            // substitutes a model silently.
            StartupPlan::Ask { refused, notice } => {
                refused_startup = Some(hrdr_tui::RefusedDefault { refused, notice });
            }
            // Nobody can answer: name the model and why, and run on it.
            StartupPlan::Headless { reference, notice } => {
                eprintln!("hrdr: {notice}");
                config.model = reference;
            }
            StartupPlan::Exit(error) => {
                if run_json {
                    emit_run_json_error(RunExitClass::Provider, &format!("{error:#}"));
                }
                eprintln!("hrdr: {error:#}");
                return if is_run {
                    run_exit::PROVIDER
                } else {
                    // Non-`run` refusals keep clap's usage code (2), as before.
                    run_exit::USAGE
                };
            }
        }
    }

    // Resolve the context window (drives the status bar's "X of Y" + the
    // auto-compaction threshold). Precedence: an explicit config/provider value
    // wins; else the models.dev catalog answers network-free (`Agent::new` picks
    // it up and publishes it before the first frame); else the endpoint's own
    // advertisement (vLLM's `max_model_len`, llama.cpp's `/props` n_ctx, …) is
    // learned in the background — the TUI probes it via `spawn_context_probe`,
    // and `hrdr run` awaits it inside `run_headless` before the turn.
    //
    // Nothing here waits on the network: a slow or firewall-DROPped endpoint must
    // not hold first paint open, and the probe that used to sit here cost every
    // launch a `GET /v1/models` (plus `/props`) round trip — up to the whole 3s
    // budget — for a window the catalog often already knows.
    if config.context_window.is_none() {
        // The Codex endpoint 401s on `/v1/models`, so a server probe can't read
        // it. Resolve per-model from the account catalog cache instead — now
        // that the final model is known — falling back to the preset floor.
        // Network-free.
        if config.base_url == hrdr_agent::CHATGPT_CODEX_BASE_URL {
            config.context_window = hrdr_agent::context_window_for(
                Some(config.model.provider().as_str()),
                &config.base_url,
                config.model.model(),
            );
        }
    }

    // Surface non-fatal config warnings. On the headless / models paths stderr
    // is the only channel, so print here — the display flags' own warnings
    // included. The TUI shows a startup notice instead
    // (`hrdr_app::startup_config_warning`, so don't double-report), and it
    // validates the flag-applied config it is handed, so the flag warnings are
    // in it too.
    if cli.command.is_some() {
        for w in &config_warnings {
            eprintln!("hrdr: {w}");
        }
    }

    // The working directory decides whether this session may be steered by files
    // in it. Answered before anything reads `AGENTS.md` or a project command —
    // `Agent::new` does both, and the TUI builds one immediately.
    match trust_gate(
        &config.cwd,
        cli.command.is_some(),
        &ui,
        config.unix_style_paths,
    ) {
        TrustGate::Proceed => {}
        TrustGate::Jail => {
            // Both, and the second is not optional: `jail` floors at `write` for a
            // write-capable session (it has no shell and no writers, so a writing
            // agent cannot run under it), which would hand an untrusted checkout a
            // write-capable session and load its `AGENTS.md` — the exact opposite
            // of the answer the user gave. Read-only is what makes the jail hold.
            config.sandbox = hrdr_tools::SandboxMode::Jail;
            config.read_only = true;
        }
        TrustGate::Stop => return 0,
    }

    match cli.command {
        Some(Command::Run {
            json,
            quiet,
            max_steps,
            max_cost,
            allow_unpriced,
            prompt,
        }) => {
            if let Some(cost) = max_cost
                && (!cost.is_finite() || cost < 0.0)
            {
                let error = anyhow::anyhow!("--max-cost must be a finite, non-negative number");
                if run_json {
                    emit_run_json_error(RunExitClass::Config, &error.to_string());
                }
                print_error(&error);
                return run_exit::CONFIG;
            }
            if let Some(n) = max_steps {
                config.max_steps = n;
            }
            if max_cost.is_some() {
                config.max_cost = max_cost;
            }
            // Accepted with or without `--max-cost` (a harmless no-op without a
            // cap); the flag only overrides config when actually passed.
            if allow_unpriced {
                config.allow_unpriced = true;
            }
            match run_headless(config, prompt.join(" "), json, quiet).await {
                Ok(class) => class.code(),
                Err(failure) => {
                    print_error(&failure.error);
                    failure.class.code()
                }
            }
        }
        Some(Command::Models) => match list_models(config).await {
            Ok(()) => 0,
            Err(error) => {
                print_error(&error);
                run_exit::OTHER
            }
        },
        Some(Command::Hub(_)) | Some(Command::Peer(_)) => {
            unreachable!("handled before provider setup")
        }
        // Trailing words are a command for the TUI to run at startup — the same
        // line the input box would take. Joined, so `hrdr /model gpt-5` and
        // `hrdr "/model gpt-5"` mean the same thing.
        None => {
            let command = (!cli.input.is_empty()).then(|| cli.input.join(" "));
            let explicit_model = cli.model.is_some();
            match hrdr_tui::run(
                config,
                ui,
                LOGO_ART,
                command,
                refused_startup,
                launch_overrides,
                explicit_model,
            )
            .await
            {
                Ok(()) => 0,
                Err(error) => {
                    print_error(&error);
                    run_exit::OTHER
                }
            }
        }
    }
}

/// What the trust check decided for this session.
enum TrustGate {
    /// The directory is trusted: start normally.
    Proceed,
    /// Not trusted: start jailed — read the tree, run nothing out of it.
    Jail,
    /// The user cancelled. Start nothing.
    Stop,
}

/// Decide whether this working directory may steer the session, asking the user
/// the first time hrdr is opened in it.
///
/// `headless` covers every path with nobody at the keyboard (`hrdr run …`,
/// `hrdr models`). There is no one to answer, and the two silent answers are both
/// wrong: trusting by default makes the gate bypassable by adding a subcommand,
/// and refusing to start breaks every script in a fresh checkout. Jailing is the
/// third option — the script runs, on the restricted tool set, and says so.
fn trust_gate(
    cwd: &std::path::Path,
    headless: bool,
    ui: &hrdr_app::UiConfig,
    unix_style_paths: bool,
) -> TrustGate {
    trust_gate_with(
        cwd,
        headless,
        hrdr_agent::trust::is_trusted(cwd),
        unix_style_paths,
        |c| ask_to_trust(c, ui, unix_style_paths),
    )
}

/// The decision itself, with the store read and the question already supplied —
/// so the table below is testable without moving this process's XDG roots or
/// finding a terminal to answer on.
fn trust_gate_with(
    cwd: &std::path::Path,
    headless: bool,
    trusted: bool,
    unix_style_paths: bool,
    ask: impl FnOnce(&std::path::Path) -> hrdr_agent::trust::TrustChoice,
) -> TrustGate {
    use hrdr_agent::trust;

    if trusted {
        return TrustGate::Proceed;
    }
    if headless {
        eprintln!(
            "hrdr: {} is not a trusted directory — running in jail mode (read-only, no shell).\n\
             hrdr: open hrdr here interactively once to decide.",
            hrdr_tools::display_path(cwd, unix_style_paths)
        );
        return TrustGate::Jail;
    }
    match ask(cwd) {
        trust::TrustChoice::Trusted => {
            if let Err(e) = trust::trust(cwd, unix_style_paths) {
                // Recording failed, but the user did answer. Honour the answer for
                // this session and say the answer will not stick, rather than
                // silently downgrading them to a jail they did not ask for.
                eprintln!("hrdr: could not record this directory as trusted: {e:#}");
                eprintln!("hrdr: continuing for this session; you will be asked again.");
            }
            TrustGate::Proceed
        }
        trust::TrustChoice::Untrusted => {
            // The menu's screen is gone by now, so say what was chosen — a
            // session that is quietly missing its shell reads as a bug.
            eprintln!("hrdr: opening jailed — read-only tools, no shell, no project instructions.");
            TrustGate::Jail
        }
        trust::TrustChoice::Cancel => TrustGate::Stop,
    }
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
) -> hrdr_agent::trust::TrustChoice {
    hrdr_tui::ask_trust(cwd, LOGO_ART, ui, unix_style_paths)
}

/// Headless single-turn run. Default: reply text on stdout, tool/usage chrome
/// on stderr. `--json`: newline-delimited JSON events on stdout (scripting).
/// `--quiet`: text only. Returns the exit class on success (`MaxSteps` if any
/// turn hit the limit, even if a later delivery turn completed); a failure has
/// already emitted its `--json` `error` event.
async fn run_headless(
    config: AgentConfig,
    prompt: String,
    json: bool,
    quiet: bool,
) -> std::result::Result<RunExitClass, HeadlessFailure> {
    // The endpoint's advertised context window (drives the auto-compaction
    // threshold) is probed here, before the turn — but ONLY when the catalog
    // couldn't answer, and `context_window_for` is a network-free cache read.
    // A catalogued model (the usual `hrdr run`) thus never touches the network
    // at startup, exactly like the TUI; the one case that probes is an
    // uncatalogued model on a local server (llama.cpp/vLLM), whose endpoint is
    // on the same machine and answers in milliseconds.
    let mut config = config;
    if config.context_window.is_none()
        && config
            .resolve_acp_provider(config.model.provider().as_str())
            .is_none()
        && config.base_url != hrdr_agent::CHATGPT_CODEX_BASE_URL
        && hrdr_agent::context_window_for(
            Some(config.model.provider().as_str()),
            &config.base_url,
            config.model.model(),
        )
        .is_none()
    {
        let probe = hrdr_llm::Client::new(
            config.base_url.clone(),
            config.api_key.clone(),
            config.model.model().to_string(),
        );
        // Same 3s budget as the startup probe that used to sit in `main` — a
        // firewall-DROPped endpoint must not hold the run open, and a timeout is
        // simply "we cannot know".
        config.context_window =
            tokio::time::timeout(Duration::from_secs(3), probe.context_window())
                .await
                .ok()
                .flatten();
    }
    let session_messaging = config.session_messaging;
    let headless_model = config.model.model().to_string();
    let headless_provider = Some(config.model.provider().to_string());
    let headless_base_url = config.base_url.clone();
    let session_id = headless_messaging::session_id();
    // Point sub-agent transcripts at this run's session directory (matching the
    // TUI layout) regardless of whether IPC session messaging is enabled.
    let subagent_dir =
        hrdr_agent::child_transcript_dir(&config.cwd.display().to_string(), &session_id);
    config.child_transcript_dir = Some(std::sync::Arc::new(std::sync::Mutex::new(Some(
        subagent_dir,
    ))));
    let mut agent = match Agent::new(config) {
        Ok(agent) => agent,
        Err(error) => return Err(headless_failure(json, RunExitClass::Config, error)),
    };
    // Prepare the outgoing prompt: expand `@file` mentions and route any
    // `@agent` mention to the matching sub-agent (parity with the TUI), and
    // expand `todo#N` / `task#N` references against this agent's own list.
    let todos = agent.todos_owned();
    let outgoing = hrdr_app::prepare_outgoing_tracked(
        &prompt,
        agent.agent_names(),
        &agent.cwd(),
        agent.project_instructions(),
        &todos,
        agent.unix_style_paths(),
    );
    // Connect any configured MCP servers before the turn (their tools join the
    // set); surface the per-server status on stderr unless quiet.
    for notice in agent.connect_mcp().await {
        if !quiet {
            chrome_line(
                crossterm::style::Color::DarkGrey,
                &format!("[{notice}]"),
                "",
            );
        }
    }
    // A headless run is a one-turn session: session hooks bracket the turn.
    for note in agent
        .run_session_hooks(hrdr_tools::HookEvent::SessionStart)
        .await
    {
        if !quiet {
            chrome_line(crossterm::style::Color::DarkGrey, &format!("[{note}]"), "");
        }
    }
    // Headless runs have no interactive steering: enqueue the prompt as the
    // turn's opener (the same queue an interactive steer would use) and run.
    let mailbox = hrdr_agent::Mailbox::new();
    // Sent and displayed forms are the same here (nothing echoes a headless
    // prompt back), so the expanded text is both — plus any `@image.png` /
    // `@doc.pdf` attachments, which ride on the message rather than in it.
    let display = outgoing.text().to_string();
    // The mailbox is bounded, unlike the queue this replaced: a prompt whose own
    // text (attachments are not counted) overflows it cannot be handed to the
    // turn at all, and saying so is better than running a turn that never sees
    // the question.
    if mailbox.send(hrdr_agent::Envelope::user(outgoing.into_steer(display)))
        != hrdr_agent::messaging::SendStatus::Accepted
    {
        let error = anyhow::anyhow!(
            "the prompt is too large for the agent's message queue ({} bytes of queued text)",
            hrdr_agent::seam::MAX_INBOX_BYTES
        );
        return Err(headless_failure(json, RunExitClass::Config, error));
    }
    let messaging = headless_messaging::HeadlessMessaging::start(
        session_messaging,
        session_id,
        &agent.cwd(),
        &prompt,
        &mailbox,
        quiet,
    )
    .await;
    let registry = agent.registry();
    let sandbox_mode = agent.sandbox_policy().mode;
    registry.register_headless_main(
        mailbox.clone(),
        headless_model,
        headless_provider,
        headless_base_url,
        sandbox_mode,
    );
    if let Some(messaging) = &messaging {
        // Headless runs wire local IPC session messaging only; `[[peers]]`
        // remote discovery/outbox is set up by the interactive frontend.
        registry.set_cross_session_messaging(Some(hrdr_agent::CrossSessionPeerContext {
            messaging: messaging.view(),
            peer_discovery: None,
            remote: None,
        }));
    }
    let main_wake = registry.main_wake();
    let background_tasks = agent.background_tasks();
    let main_notices = std::sync::Arc::new(std::sync::Mutex::new(
        headless_messaging::MainNoticeSink::new(registry.clone()),
    ));
    let event_notices = std::sync::Arc::clone(&main_notices);
    let recorder = registry.clone();
    // The first queued input is this run's prompt; later queued input is a
    // steer. `TurnDone` is emitted after `agent.run` returns so it can carry
    // the turn's end reason.
    let mut first_input = true;
    let saw_turn_done = std::cell::Cell::new(false);
    let mut on_event = |ev| {
        if matches!(ev, AgentEvent::PeerDelivered { .. }) {
            // An accepted message's `PeerRelayed` notice is recorded before the
            // turn delivers it, so emit it before the `PeerDelivered` event
            // reaches the output (and before the turn ends).
            drain_headless_notices(&event_notices, json, quiet);
            recorder.record(hrdr_agent::MAIN_KEY, &ev);
        }
        if json {
            if matches!(&ev, AgentEvent::TurnDone) {
                saw_turn_done.set(true);
                return;
            }
            if let Some(line) = event_json(&ev, first_input) {
                println!("{line}");
                let _ = std::io::stdout().flush();
            }
            if matches!(&ev, AgentEvent::Steered(_)) {
                first_input = false;
            }
            return;
        }
        match ev {
            AgentEvent::Text(t) => {
                print!("{}", sanitize_terminal_text(&t));
                let _ = std::io::stdout().flush();
            }
            AgentEvent::Reasoning(_) => {}
            AgentEvent::ToolStart { name, args, .. } if !quiet => {
                chrome_line(
                    crossterm::style::Color::DarkYellow,
                    &format!("⚙ {name}"),
                    &format!(" {}", hrdr_tools::truncate_inline(&args, 120)),
                );
            }
            AgentEvent::ToolOutput { chunk, .. } if !quiet => {
                chrome_fragment(
                    crossterm::style::Color::DarkGrey,
                    &sanitize_terminal_text(&chunk),
                );
                let _ = std::io::stderr().flush();
            }
            AgentEvent::Notice(text) if !quiet => {
                chrome_line(crossterm::style::Color::DarkGrey, &format!("[{text}]"), "")
            }
            AgentEvent::PeerRelayed { from, to, text } if !quiet => chrome_line(
                crossterm::style::Color::DarkGrey,
                &sanitize_terminal_text(&format!("[peer DM {from} → {to}] {text}")),
                "",
            ),
            AgentEvent::ToolEnd { name, ok, .. } if !quiet => {
                let (mark, colour) = if ok {
                    ("✓", crossterm::style::Color::DarkGreen)
                } else {
                    ("✗", crossterm::style::Color::DarkRed)
                };
                chrome_line(colour, mark, &format!(" {name}"));
            }
            AgentEvent::Usage {
                prompt_tokens,
                completion_tokens,
                cached_prompt_tokens,
                reasoning_tokens,
                session_cost_usd,
                cost_partial,
                ..
            } if !quiet => {
                let cached = cached_prompt_tokens
                    .map(|c| format!(" ({c} cached)"))
                    .unwrap_or_default();
                let reasoning = reasoning_tokens
                    .map(|r| format!(" · reasoning {r}"))
                    .unwrap_or_default();
                let cost = session_cost_usd
                    .map(|c| {
                        format!(
                            " · est. {}",
                            hrdr_app::fmt_cost_maybe_partial(c, cost_partial)
                        )
                    })
                    .unwrap_or_default();
                chrome_line(
                    crossterm::style::Color::DarkGrey,
                    &format!(
                        "[usage] ctx {prompt_tokens}{cached} · out {completion_tokens}{reasoning}{cost}"
                    ),
                    "",
                );
            }
            AgentEvent::TurnDone => println!(),
            _ => {}
        }
    };
    // The prompt's turn, then any queued accepted peer or sub-agent message:
    // the command ends once that bounded queue drains. Cross-session admission
    // closes after the prompt's turn; same-session sub-agent ingress keeps the
    // main mailbox (and `main_wake`) live while a background sub-agent runs.
    let mut hit_max_steps = false;
    let mut result = agent.run(mailbox.clone(), &mut on_event).await;
    note_headless_turn_end(&agent, json, &saw_turn_done, &mut hit_max_steps);
    let mut messaging_closed = false;
    loop {
        drain_headless_notices(&main_notices, json, quiet);
        if result.is_err() {
            break;
        }
        if !messaging_closed {
            if let Some(messaging) = &messaging {
                let _ = messaging.next_turn(&mailbox).await;
            }
            messaging_closed = true;
        }
        if !headless_messaging::main_has_deliverable_work(&mailbox, &background_tasks) {
            headless_messaging::wait_for_main_work(
                &mailbox,
                &registry,
                &background_tasks,
                &main_wake,
            )
            .await;
            drain_headless_notices(&main_notices, json, quiet);
        }
        if !headless_messaging::main_has_deliverable_work(&mailbox, &background_tasks) {
            break;
        }
        result = agent.run(mailbox.clone(), &mut on_event).await;
        note_headless_turn_end(&agent, json, &saw_turn_done, &mut hit_max_steps);
    }
    drain_headless_notices(&main_notices, json, quiet);
    if let Some(messaging) = messaging {
        let undelivered = messaging.finish().await;
        if undelivered > 0 && !quiet {
            chrome_line(
                crossterm::style::Color::DarkGrey,
                &format!("[{undelivered} peer message(s) were not delivered]"),
                "",
            );
        }
    }
    for note in agent
        .run_session_hooks(hrdr_tools::HookEvent::SessionEnd)
        .await
    {
        if !quiet {
            chrome_line(crossterm::style::Color::DarkGrey, &format!("[{note}]"), "");
        }
    }
    if let Err(error) = result {
        let class = classify_run_error(&error);
        return Err(headless_failure(json, class, error));
    }
    Ok(if hit_max_steps {
        RunExitClass::MaxSteps
    } else {
        RunExitClass::Completed
    })
}

/// Report a headless failure: emit the `--json` `error` event when requested
/// and carry the class for the exit status.
fn headless_failure(json: bool, class: RunExitClass, error: anyhow::Error) -> HeadlessFailure {
    if json {
        emit_run_json_error(class, &format!("{error:#}"));
    }
    HeadlessFailure { class, error }
}

/// Classify a failed turn from its typed signals, never from message text.
/// A `user_prompt` hook block is `Other`; anything that is not one of the typed
/// signals is a provider/model failure (covering every unclassified run error).
fn classify_run_error(error: &anyhow::Error) -> RunExitClass {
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

fn drain_headless_notices(
    sink: &std::sync::Mutex<headless_messaging::MainNoticeSink>,
    json: bool,
    quiet: bool,
) {
    let notices = sink
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .drain_notices();
    emit_headless_main_notices(notices, json, quiet);
}

/// Print accepted-message notices for a headless run. `PeerRelayed` is
/// recorded outside the turn's event stream on `MAIN_KEY` (so the turn never
/// printed it); `PeerDelivered` already travelled through the turn's `on_event`
/// sink (and was recorded there), so it is not printed twice.
fn emit_headless_main_notices(notices: Vec<AgentEvent>, json: bool, quiet: bool) {
    for event in notices {
        if !matches!(event, AgentEvent::PeerRelayed { .. }) {
            continue;
        }
        if json {
            if let Some(line) = event_json(&event, false) {
                println!("{line}");
                let _ = std::io::stdout().flush();
            }
        } else if !quiet && let AgentEvent::PeerRelayed { from, to, text } = &event {
            chrome_line(
                crossterm::style::Color::DarkGrey,
                &sanitize_terminal_text(&format!("[peer DM {from} → {to}] {text}")),
                "",
            );
        }
    }
}

#[test]
fn peer_event_json_preserves_sender_and_distinguishes_human_input() {
    let sender = hrdr_agent::PeerIdentity {
        session_id: "peer-1".into(),
        session_name: "review\n\u{1b}".into(),
        cwd: "repo".into(),
        agent: "reviewer".into(),
        machine: None,
        fingerprint: None,
        harness: None,
    };
    let encoded = event_json(
        &AgentEvent::PeerDelivered {
            sender: sender.clone(),
            text: "framed peer text".into(),
        },
        false,
    )
    .expect("a peer message is on the stream");
    assert!(!encoded.contains(['\n', '\u{1b}']));
    let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    assert_eq!(value["type"], "peer");
    assert_eq!(value["sender"], serde_json::to_value(sender).unwrap());
    assert_eq!(value["text"], "framed peer text");
    let prompt: serde_json::Value =
        serde_json::from_str(&event_json(&AgentEvent::Steered("human".into()), true).unwrap())
            .unwrap();
    assert_eq!(
        prompt,
        serde_json::json!({"type": "prompt", "text": "human"})
    );
    let steer: serde_json::Value =
        serde_json::from_str(&event_json(&AgentEvent::Steered("human".into()), false).unwrap())
            .unwrap();
    assert_eq!(steer, serde_json::json!({"type": "steer", "text": "human"}));
}

#[test]
fn peer_relayed_event_json_preserves_from_to_and_text() {
    let encoded = event_json(
        &AgentEvent::PeerRelayed {
            from: "task#1".into(),
            to: "task#2".into(),
            text: "found it".into(),
        },
        false,
    )
    .expect("a relayed peer message is on the stream");
    let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    assert_eq!(
        value,
        serde_json::json!({
            "type": "peer_relayed",
            "from": "task#1",
            "to": "task#2",
            "text": "found it"
        })
    );
}

/// One [`AgentEvent`] as a single-line JSON object (`hrdr run --json`), or
/// `None` for an event the stream does not carry. `first_input` labels a
/// [`AgentEvent::Steered`] as `prompt` for the run's opening input and `steer`
/// for later queued input. [`AgentEvent::TurnDone`] is emitted by
/// [`emit_done_json`] so it can carry the turn's end reason.
fn event_json(ev: &AgentEvent, first_input: bool) -> Option<String> {
    use serde_json::json;
    let v = match ev {
        AgentEvent::Text(t) => json!({"type": "text", "text": t}),
        AgentEvent::Reasoning(t) => json!({"type": "reasoning", "text": t}),
        AgentEvent::ToolStart { id, name, args } => {
            json!({"type": "tool_start", "id": id, "name": name, "args": args})
        }
        AgentEvent::ToolOutput { id, chunk } => {
            json!({"type": "tool_output", "id": id, "chunk": chunk})
        }
        AgentEvent::ToolEnd {
            id,
            name,
            result,
            ok,
        } => {
            json!({"type": "tool_end", "id": id, "name": name, "ok": ok, "result": result})
        }
        AgentEvent::History(msgs) => json!({"type": "history", "messages": msgs.len()}),
        AgentEvent::Notice(text) => json!({"type": "notice", "text": text}),
        AgentEvent::Steered(text) => {
            let kind = if first_input { "prompt" } else { "steer" };
            json!({"type": kind, "text": text})
        }
        AgentEvent::PeerDelivered { sender, text } => {
            json!({"type": "peer", "sender": sender, "text": text})
        }
        AgentEvent::PeerRelayed { from, to, text } => {
            json!({"type": "peer_relayed", "from": from, "to": to, "text": text})
        }
        AgentEvent::TodoUpdated(todos) => json!({"type": "todo", "todos": todos}),
        AgentEvent::Usage {
            prompt_tokens,
            completion_tokens,
            decode_ms,
            cached_prompt_tokens,
            cache_creation_tokens,
            reasoning_tokens,
            cost_usd,
            session_cost_usd,
            cost_partial,
            // The provider's quota report is the status line's business, not
            // this event stream's.
            ..
        } => {
            json!({
                "type": "usage",
                "prompt_tokens": prompt_tokens,
                "completion_tokens": completion_tokens,
                "decode_ms": decode_ms,
                "cached_prompt_tokens": cached_prompt_tokens,
                "cache_creation_tokens": cache_creation_tokens,
                "reasoning_tokens": reasoning_tokens,
                "cost_usd": cost_usd,
                "session_cost_usd": session_cost_usd,
                "cost_partial": cost_partial,
            })
        }
        AgentEvent::TurnDone => return None,
        // The provider's quota report is the status line's business, as on
        // `Usage` above.
        AgentEvent::Quota(_) => return None,
    };
    Some(v.to_string())
}

/// Print available model ids, one per line.
/// `hrdr models` — every model this machine can actually reach, one
/// `provider://model` identity per line, ready to paste into `--model`.
///
/// It lists ALL providers, not the one in effect: which provider you happen to be
/// on has nothing to do with which ones you are set up for, and the whole point of
/// the listing is to find the identity to switch to. The refresh is awaited here
/// (unlike the session's background one) because it IS the command — with fresh
/// per-provider caches it costs nothing, and on a cold one it is the difference
/// between a real answer and an empty list.
async fn list_models(config: AgentConfig) -> Result<()> {
    hrdr_agent::refresh_models(config.clone()).await;
    let active = config.model.provider().as_str().to_string();
    for m in hrdr_agent::available_models(&config, Some(&active)) {
        println!("{}://{}", m.provider, m.model);
    }
    Ok(())
}

#[cfg(test)]
mod trust_gate_tests {
    use super::*;
    use hrdr_agent::trust::TrustChoice;

    fn never_asked(_: &std::path::Path) -> TrustChoice {
        panic!("a trusted directory must not be asked about")
    }

    #[test]
    fn a_trusted_directory_is_never_asked_about() {
        let g = trust_gate_with(std::path::Path::new("/x"), false, true, true, never_asked);
        assert!(matches!(g, TrustGate::Proceed));
    }

    /// Headless has nobody to answer, so it takes the middle answer rather than
    /// the two bad ones — the script runs, jailed, and stderr says why.
    #[test]
    fn headless_in_an_unknown_directory_jails_instead_of_asking() {
        let g = trust_gate_with(std::path::Path::new("/x"), true, false, true, never_asked);
        assert!(matches!(g, TrustGate::Jail));
    }

    /// A trusted directory short-circuits ahead of the headless branch: adding a
    /// subcommand must not turn an answered directory into a jailed one.
    #[test]
    fn headless_still_honours_an_existing_answer() {
        let g = trust_gate_with(std::path::Path::new("/x"), true, true, true, never_asked);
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
                    "trust_gate_tests::trust_path_headless_child",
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
                    "hrdr: {label} is not a trusted directory — running in jail mode (read-only, no shell).\nhrdr: open hrdr here interactively once to decide.\n"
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
            trust_gate_with(&cwd, true, false, style, never_asked),
            TrustGate::Jail
        ));
    }

    #[test]
    fn trust_recording_failure_stderr() {
        for style in [true, false] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "trust_gate_tests::trust_recording_failure_child",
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
                    "{expected}\nhrdr: continuing for this session; you will be asked again.\n"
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
            trust_gate_with(&sandbox, false, false, style, |cwd| {
                assert_eq!(cwd, sandbox);
                asked = true;
                TrustChoice::Trusted
            }),
            TrustGate::Proceed
        ));
        assert!(asked);
        assert!(!hrdr_agent::trust::is_trusted(&sandbox));
    }

    #[test]
    fn trust_path_style_preserves_question_and_choice() {
        let cwd = std::path::Path::new(r"C:\work/mixed\literal");
        for style in [true, false] {
            for choice in [TrustChoice::Untrusted, TrustChoice::Cancel] {
                let mut asked = false;
                let gate = trust_gate_with(cwd, false, false, style, |actual| {
                    asked = true;
                    assert_eq!(actual.as_os_str(), cwd.as_os_str());
                    choice
                });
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
        let jailed = trust_gate_with(std::path::Path::new("/x"), false, false, true, |_| {
            TrustChoice::Untrusted
        });
        assert!(matches!(jailed, TrustGate::Jail));
        let stopped = trust_gate_with(std::path::Path::new("/x"), false, false, true, |_| {
            TrustChoice::Cancel
        });
        assert!(matches!(stopped, TrustGate::Stop));
    }
}

#[cfg(test)]
mod cli_tests {
    use super::*;
    use clap::Parser;

    /// A trailing command reaches the TUI as one line, whatever its syntax.
    ///
    /// `hrdr /new`, `hrdr /model`, `hrdr :review …`, `hrdr '!git status'` — none of
    /// these are subcommands, and none of them should be *mistaken* for one. They
    /// are the line the input box would have taken, handed over before the first
    /// frame.
    /// A bare `hrdr` is neither a subcommand nor startup input: it opens the TUI
    /// with nothing queued.
    #[test]
    fn no_command_is_no_startup_input() {
        let cli = Cli::parse_from(["hrdr"]);
        assert!(cli.command.is_none());
        assert!(cli.input.is_empty());
    }

    #[test]
    fn a_trailing_command_is_collected_for_the_tui() {
        for (argv, want) in [
            (vec!["hrdr", "/new"], "/new"),
            (vec!["hrdr", "/model"], "/model"),
            // Unquoted words after the command are part of it: `hrdr /model gpt-5`
            // must mean what `hrdr "/model gpt-5"` means.
            (vec!["hrdr", "/model", "gpt-5"], "/model gpt-5"),
            (vec!["hrdr", ":review", "src/lib.rs"], ":review src/lib.rs"),
            (vec!["hrdr", "!git status"], "!git status"),
            (vec!["hrdr", "fix the failing test"], "fix the failing test"),
        ] {
            let cli = Cli::parse_from(&argv);
            assert!(cli.command.is_none(), "{argv:?} is not a subcommand");
            assert_eq!(cli.input.join(" "), want, "{argv:?}");
        }
    }

    /// `--allow-unpriced` is accepted on `run` both with and without
    /// `--max-cost` — without a cap it is a harmless no-op, not a parse error.
    #[test]
    fn allow_unpriced_parses_with_and_without_max_cost() {
        let run = |argv: &[&str]| match Cli::parse_from(argv).command {
            Some(Command::Run {
                allow_unpriced,
                max_cost,
                ..
            }) => (allow_unpriced, max_cost),
            _ => panic!("expected a Run command"),
        };
        // With a cap.
        assert_eq!(
            run(&["hrdr", "run", "--allow-unpriced", "--max-cost", "1.5", "hi"]),
            (true, Some(1.5))
        );
        // Without a cap: still parses, cap is None.
        assert_eq!(
            run(&["hrdr", "run", "--allow-unpriced", "hi"]),
            (true, None)
        );
        // Absent: defaults to false.
        assert_eq!(run(&["hrdr", "run", "hi"]), (false, None));
    }

    /// Flags still bind to hrdr, not to the command — as long as they come first.
    #[test]
    fn flags_before_the_command_still_reach_hrdr() {
        let cli = Cli::parse_from(["hrdr", "--model", "zen://kimi-k2", "--vim", "/model"]);
        assert_eq!(cli.model.as_deref(), Some("zen://kimi-k2"));
        assert!(cli.vim);
        assert_eq!(cli.input.join(" "), "/model");
    }

    /// The display flags all reach `UiConfig` through one path — the same one
    /// `--icons` takes — and that path validates them: `UiConfig::load_diagnosed`
    /// runs before any flag is parsed, so a mistyped `--glyph-mode` would
    /// otherwise be reported nowhere. That report reaches the headless stderr
    /// only; the TUI's startup notice cannot see the flags (`docs/backlog.md`).
    #[test]
    fn display_flags_reach_the_ui_config_and_are_validated() {
        let cli = Cli::parse_from([
            "hrdr",
            "--icons",
            "unicode",
            "--glyph-mode",
            "ascii",
            "--color",
            "256",
        ]);
        let mut ui = hrdr_app::UiConfig::default();
        let (overrides, warnings) = apply_ui_flags(&mut ui, &cli);
        assert_eq!(ui.icons.as_deref(), Some("unicode"));
        assert_eq!(ui.glyph_mode.as_deref(), Some("ascii"));
        assert_eq!(ui.color.as_deref(), Some("256"));
        assert_eq!(overrides.icons.as_deref(), Some("unicode"));
        assert_eq!(overrides.glyph_mode.as_deref(), Some("ascii"));
        assert_eq!(overrides.color.as_deref(), Some("256"));
        assert!(warnings.is_empty(), "{warnings:?}");

        // Omitted flags leave the configured value alone.
        let cli = Cli::parse_from(["hrdr"]);
        let mut ui = hrdr_app::UiConfig {
            glyph_mode: Some("ascii".to_string()),
            color: Some("16".to_string()),
            ..Default::default()
        };
        let (overrides, warnings) = apply_ui_flags(&mut ui, &cli);
        assert!(warnings.is_empty());
        assert_eq!(overrides, hrdr_app::UiLaunchOverrides::default());
        assert_eq!(ui.glyph_mode.as_deref(), Some("ascii"));
        assert_eq!(ui.color.as_deref(), Some("16"));

        // A typo is the loader's blind spot, and the probe warns about it
        // instead of the headless path starting silently. The value still lands
        // (it resolves to `auto`, as documented).
        let cli = Cli::parse_from(["hrdr", "--glyph-mode", "ansii"]);
        let mut ui = hrdr_app::UiConfig::default();
        let (_, warnings) = apply_ui_flags(&mut ui, &cli);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("glyph_mode")
                && warnings[0].contains("ansii")
                && warnings[0].contains("auto, unicode, ascii"),
            "{warnings:?}"
        );
        assert_eq!(ui.glyph_mode.as_deref(), Some("ansii"));

        // The probe validates the FLAGS, not the loaded config: a file or env
        // value the loader already reported is not reported a second time,
        // because an absent flag clears its field instead of leaving the
        // configured value in. The probe carries the rest of the config through
        // (`..ui.clone()`), which is what keeps a future `validate()` check
        // covered without a second field list to keep in step.
        let mut ui = hrdr_app::UiConfig {
            icons: Some("nerdfont".to_string()),
            glyph_mode: Some("ansii".to_string()),
            color: Some("truecolor".to_string()),
            statusbar: Some("compact".to_string()),
            statusbar_renderer: Some("builtin".to_string()),
            ..Default::default()
        };
        let loading_typos = ui.validate();
        assert_eq!(loading_typos.len(), 5, "{loading_typos:?}");
        let cli = Cli::parse_from(["hrdr"]);
        assert!(
            apply_ui_flags(&mut ui, &cli).1.is_empty(),
            "the loader's own warnings must not be repeated"
        );
    }

    /// A leading global flag must not push a subcommand into the TUI input:
    /// `hrdr --model X run "hi"` is a headless run, not the TUI command `run hi`.
    /// (clap's `args_conflicts_with_subcommands` used to stop recognizing
    /// subcommand names once any flag had been parsed.)
    #[test]
    fn a_subcommand_is_not_swallowed_by_a_leading_flag() {
        // `run` / `models` are subcommands; a leading global flag must not push
        // them into the TUI input.
        let cli = Cli::parse_from(["hrdr", "--model", "zen://kimi-k2", "run", "hi"]);
        assert_eq!(
            cli.model.as_deref(),
            Some("zen://kimi-k2"),
            "--model still binds"
        );
        match cli.command {
            Some(Command::Run { prompt, .. }) => assert_eq!(prompt.join(" "), "hi"),
            _ => panic!("`--model X run hi` must be the run subcommand"),
        }
        assert!(cli.input.is_empty());

        let cli = Cli::parse_from(["hrdr", "--vim", "run", "fix", "the", "bug"]);
        match cli.command {
            Some(Command::Run { prompt, .. }) => assert_eq!(prompt.join(" "), "fix the bug"),
            _ => panic!("`--vim run …` must be the run subcommand"),
        }
        assert!(cli.input.is_empty());

        let cli = Cli::parse_from(["hrdr", "--model", "zen://kimi-k2", "models"]);
        assert!(
            matches!(cli.command, Some(Command::Models)),
            "`--model X models`"
        );
        assert!(cli.input.is_empty());
    }

    /// `--provider` is GONE: the provider is named in the model, or not at all.
    /// Passing it is an error, not a silently-ignored flag.
    #[test]
    fn the_provider_flag_no_longer_exists() {
        assert!(
            Cli::try_parse_from(["hrdr", "--provider", "zen"]).is_err(),
            "--provider must not parse — it is spelled `--model zen://<model>` now"
        );
    }

    /// `--model` takes a whole `provider://model` identity or a bare model id, and
    /// hands them to `ModelSpec` unchanged — `://` is the only separator, so a
    /// slashed or colon'd model id is never mistaken for a provider.
    #[test]
    fn the_model_flag_takes_a_spec_of_either_shape() {
        use hrdr_agent::{ModelRef, ModelSpec};
        let spec = |argv: [&str; 3]| -> ModelSpec {
            Cli::parse_from(argv)
                .model
                .expect("--model was passed")
                .parse()
                .expect("a valid spec")
        };
        let base: ModelRef = "zen://kimi-k2".parse().unwrap();

        // A URI sets the whole identity.
        let full = spec(["hrdr", "--model", "chatgpt://gpt-5.5"]);
        assert_eq!(full, ModelSpec::Full("chatgpt://gpt-5.5".parse().unwrap()));
        assert_eq!(
            full.apply(&base),
            Some("chatgpt://gpt-5.5".parse().unwrap())
        );

        // A bare id keeps the provider in effect — slashes and colons included.
        for (arg, want) in [
            ("gpt-5.5", "zen://gpt-5.5"),
            ("moonshotai/kimi-k2", "zen://moonshotai/kimi-k2"),
            ("llama3:8b", "zen://llama3:8b"),
        ] {
            let s = spec(["hrdr", "--model", arg]);
            assert!(matches!(s, ModelSpec::ModelOnly(_)), "{arg}");
            assert_eq!(s.apply(&base), Some(want.parse().unwrap()), "{arg}");
        }
    }

    /// The subcommands still win: adding a trailing command must not have turned
    /// `hrdr run …` or `hrdr models` into TUI input.
    #[test]
    fn subcommands_are_not_swallowed_by_the_trailing_command() {
        let cli = Cli::parse_from(["hrdr", "run", "fix", "the", "bug"]);
        match cli.command {
            Some(Command::Run { prompt, .. }) => assert_eq!(prompt.join(" "), "fix the bug"),
            _ => panic!("`hrdr run` must still be the run subcommand"),
        }
        assert!(cli.input.is_empty());

        let cli = Cli::parse_from(["hrdr", "models"]);
        assert!(matches!(cli.command, Some(Command::Models)));
    }

    /// The launch identity, settled: a URI names the whole thing, a bare id rides on
    /// the provider already in effect, and nothing at all resumes the last-used one.
    #[test]
    fn the_model_spec_layers_settle_the_launch_identity() {
        use hrdr_agent::{LastModels, ModelRef, ModelSpec};
        let spec = |s: &str| s.parse::<ModelSpec>().unwrap();
        // The store, explicit — never the developer's real `last_model.json`.
        let store = |last: Option<&str>| LastModels {
            last: last.map(|s| s.parse::<ModelRef>().unwrap()),
            ..Default::default()
        };
        let cfg = AgentConfig::default();
        let got = |last: Option<&str>, specs: &[ModelSpec]| {
            settle_identity(&store(last), specs, &cfg)
                .expect("resolves")
                .to_string()
        };

        // `--model chatgpt://gpt-5.5` sets the WHOLE identity — it does not matter
        // what was in effect before. (`chatgpt` folds onto the merged `openai`.)
        assert_eq!(
            got(Some("zen://kimi-k2"), &[spec("chatgpt://gpt-5.5")]),
            "openai://gpt-5.5"
        );
        // `--model gpt-5.5` (bare) keeps the provider in effect.
        assert_eq!(
            got(Some("zen://kimi-k2"), &[spec("gpt-5.5")]),
            "zen://gpt-5.5"
        );
        // Nothing named: the last-used identity is resumed, whole.
        assert_eq!(got(Some("zen://kimi-k2"), &[]), "zen://kimi-k2");
        // Nothing named and nothing used: `local://default` — the server you run,
        // serving whatever it was started with. A bare `hrdr` is this run.
        assert_eq!(got(None, &[]), hrdr_agent::DEFAULT_MODEL_REF);
        assert_eq!(
            settle_identity(&store(None), &[], &cfg)
                .unwrap()
                .provider()
                .as_str(),
            "local",
            "a bare `hrdr` is a `local` run"
        );

        // The layers COMPOSE, lowest first: a config `openrouter://deepseek-chat`
        // under a `$HRDR_MODEL=kimi-k2` means kimi-k2 ON openrouter — a bare id never
        // drops the provider a lower layer named.
        assert_eq!(
            got(None, &[spec("openrouter://deepseek-chat"), spec("kimi-k2")]),
            "openrouter://kimi-k2"
        );
        // …and a URI at a higher layer replaces the lot.
        assert_eq!(
            got(
                Some("zen://kimi-k2"),
                &[spec("openrouter://deepseek-chat"), spec("local://qwen3")]
            ),
            "local://qwen3"
        );
    }

    /// `hrdr --model 'openai://'` — a provider named with NO model. This is the
    /// interactive edge, so it gets the interactive policy: the model you last used on
    /// THAT provider, else the one it declares, else an error naming the fix.
    ///
    /// Never the model you were using somewhere else: that one belongs to the provider
    /// you are leaving, and following you onto this one is the whole bug.
    #[test]
    fn a_provider_only_model_flag_resolves_through_the_interactive_chain() {
        use hrdr_agent::{LastModels, ModelRef, ModelSpec};
        let spec: ModelSpec = "openai://".parse().unwrap();
        let cfg = AgentConfig::default();

        // 1. The model last used ON OPENAI wins.
        let store = LastModels {
            last: Some("zen://kimi-k2".parse::<ModelRef>().unwrap()),
            by_provider: [("openai".to_string(), "gpt-5.1-codex".to_string())]
                .into_iter()
                .collect(),
        };
        assert_eq!(
            settle_identity(&store, std::slice::from_ref(&spec), &cfg)
                .unwrap()
                .to_string(),
            "openai://gpt-5.1-codex"
        );

        // 2. Nothing remembered on openai, and the preset declares no model → an
        //    error that names the fix. `kimi-k2` (the provider being LEFT) is never it.
        let store = LastModels {
            last: Some("zen://kimi-k2".parse::<ModelRef>().unwrap()),
            ..Default::default()
        };
        let err = settle_identity(&store, std::slice::from_ref(&spec), &cfg)
            .unwrap_err()
            .to_string();
        assert!(err.contains("provider 'openai' needs a model"), "{err}");
        assert!(err.contains("openai://<model>"), "{err}");
        assert!(
            !err.contains("kimi-k2"),
            "never the old provider's model: {err}"
        );

        // 3. A provider that DECLARES a model answers with it, store or no store. No
        //    built-in declares one now (the merged `openai` included), so this is
        //    shown with a `[providers.*]` entry that sets `model`.
        let mut cfg_declares = AgentConfig::default();
        cfg_declares.providers.insert(
            "declares".to_string(),
            hrdr_agent::ProviderConfig {
                base_url: "https://declares.example/v1".to_string(),
                model: Some("its-own-model".to_string()),
                ..Default::default()
            },
        );
        let declares: ModelSpec = "declares://".parse().unwrap();
        assert_eq!(
            settle_identity(&LastModels::default(), &[declares], &cfg_declares)
                .unwrap()
                .to_string(),
            "declares://its-own-model"
        );
    }

    /// **THE ENDPOINT BELONGS TO THE PROVIDER.** There is no `--base-url` flag, and
    /// no `$HRDR_BASE_URL`: an endpoint may come from a built-in preset or from the
    /// `[providers.<name>]` table that defines the provider, and from nowhere else.
    /// That is what makes it impossible for a provider's key to be sent to an
    /// endpoint that is not its own.
    #[test]
    fn there_is_no_endpoint_override_flag() {
        // The flag does not parse — clap refuses an argument it does not know.
        assert!(
            Cli::try_parse_from(["hrdr", "--base-url", "http://evil.example/v1"]).is_err(),
            "--base-url must not exist"
        );
        // (`$HRDR_BASE_URL` is gone from the env table too — asserted where that table
        // lives: `hrdr_base_url_is_not_a_knob` in hrdr-agent.)
    }

    /// A bare `hrdr` still lands on the `local` preset — the easy on-ramp is
    /// unchanged: `local://default` at `http://localhost:8080/v1`.
    #[test]
    fn the_default_run_resolves_to_the_local_preset() {
        let cfg = AgentConfig::default();
        let identity = settle_identity(&hrdr_agent::LastModels::default(), &[], &cfg).unwrap();
        assert_eq!(identity.to_string(), "local://default");
        let p = cfg
            .resolve_provider(identity.provider().as_str())
            .expect("`local` is a built-in");
        assert_eq!(p.base_url, hrdr_agent::DEFAULT_BASE_URL);
        assert_eq!(p.base_url, "http://localhost:8080/v1");
    }

    /// A user-defined provider IS an endpoint definition — the only one there is.
    /// `[providers.myserver] base_url = …` + `--model myserver://qwen` resolves to
    /// that address, and the model rides on it.
    #[test]
    fn a_user_defined_provider_supplies_its_own_endpoint() {
        use hrdr_agent::ProviderConfig;
        let mut cfg = AgentConfig::default();
        cfg.providers.insert(
            "myserver".to_string(),
            ProviderConfig {
                base_url: "http://localhost:1234/v1".to_string(),
                ..Default::default()
            },
        );
        let spec: hrdr_agent::ModelSpec = "myserver://qwen".parse().unwrap();
        let identity = settle_identity(&hrdr_agent::LastModels::default(), &[spec], &cfg).unwrap();
        assert_eq!(identity.to_string(), "myserver://qwen");
        let p = cfg
            .resolve_provider(identity.provider().as_str())
            .expect("a [providers.*] table defines a provider");
        assert_eq!(p.base_url, "http://localhost:1234/v1");
    }
}

#[cfg(test)]
mod sanitize_tests {
    use super::sanitize_terminal_text;
    use std::borrow::Cow;

    /// An OSC 52 clipboard-write sequence's ESC and BEL are control chars and
    /// drop; without the ESC prefix the payload `]52;c;ZGVtbw==` is inert
    /// printed text, so no clipboard write reaches the terminal. The
    /// surrounding text survives.
    #[test]
    fn osc_52_clipboard_write_is_stripped() {
        assert_eq!(
            sanitize_terminal_text("hi \x1b]52;c;ZGVtbw==\x07 there"),
            "hi ]52;c;ZGVtbw== there"
        );
    }

    /// Layout whitespace survives the filter.
    #[test]
    fn tab_and_newline_survive() {
        assert_eq!(sanitize_terminal_text("a\tb\nc"), "a\tb\nc");
    }

    /// Clean text is returned borrowed — the hot path allocates nothing.
    #[test]
    fn clean_text_is_borrowed() {
        assert!(matches!(
            sanitize_terminal_text("plain text"),
            Cow::Borrowed(_)
        ));
    }

    /// A standalone BEL and DEL are both dropped.
    #[test]
    fn bel_and_del_are_dropped() {
        assert_eq!(sanitize_terminal_text("a\x07b\x7fc"), "abc");
    }
}

#[cfg(test)]
mod colour_tests {
    use super::colour_wanted;
    use std::ffi::OsStr;

    /// hrdr's own `NO_COLOR` check, which the pty test cannot isolate:
    /// crossterm honours the variable too, so that test stays green without it.
    #[test]
    fn no_color_set_and_non_empty_turns_colour_off() {
        assert!(!colour_wanted(true, Some(OsStr::new("1")), None));
        assert!(colour_wanted(true, Some(OsStr::new("")), None));
        assert!(colour_wanted(true, None, None));
    }

    #[test]
    fn a_dumb_terminal_or_a_redirect_turns_colour_off() {
        assert!(!colour_wanted(true, None, Some(OsStr::new("dumb"))));
        assert!(colour_wanted(
            true,
            None,
            Some(OsStr::new("xterm-256color"))
        ));
        assert!(!colour_wanted(false, None, None));
    }
}

#[cfg(test)]
mod retention_cli_tests {
    use super::Cli;
    use clap::Parser;
    use clap::error::ErrorKind;
    use hrdr_agent::AgentConfig;
    use hrdr_app::UiConfig;

    #[test]
    fn retention_flags_parse_and_apply() {
        let cli = Cli::try_parse_from([
            "hrdr",
            "--retention-session-compress-after",
            "101",
            "--retention-session-purge-after",
            "202",
            "--retention-subagent-compress-after",
            "303",
            "--retention-subagent-purge-after",
            "404",
            "--retention-command-purge-after",
            "450",
            "--retention-sweep-start-after",
            "505",
            "--retention-sweep-idle-after",
            "606",
            "--retention-sweep-interval",
            "707",
            "--retention-purge-named-sessions",
            "true",
            "--retention-keep-recent",
            "15",
        ])
        .unwrap();
        let mut cfg = AgentConfig::default();
        cli.retention.apply(&mut cfg);
        assert_eq!(cfg.retention_session_compress_after, Some(101));
        assert_eq!(cfg.retention_session_purge_after, Some(202));
        assert_eq!(cfg.retention_subagent_compress_after, Some(303));
        assert_eq!(cfg.retention_subagent_purge_after, Some(404));
        assert_eq!(cfg.retention_command_purge_after, Some(450));
        assert_eq!(cfg.retention_sweep_start_after, Some(505));
        assert_eq!(cfg.retention_sweep_idle_after, Some(606));
        assert_eq!(cfg.retention_sweep_interval, Some(707));
        assert!(cfg.retention_purge_named_sessions);
        assert_eq!(cfg.retention_keep_recent, 15);
    }

    #[test]
    fn omitted_retention_bool_flag_preserves_config() {
        let cli = Cli::try_parse_from(["hrdr"]).unwrap();
        let mut cfg = AgentConfig {
            retention_purge_named_sessions: true,
            ..Default::default()
        };
        cli.retention.apply(&mut cfg);
        assert!(cfg.retention_purge_named_sessions);

        let cli_false =
            Cli::try_parse_from(["hrdr", "--retention-purge-named-sessions", "false"]).unwrap();
        cli_false.retention.apply(&mut cfg);
        assert!(!cfg.retention_purge_named_sessions);
    }

    /// `--todo-panel-max-items` is a real flag, not just a config key.
    #[test]
    fn todo_panel_max_items_flag_parses() {
        let cli = Cli::try_parse_from(["hrdr", "--todo-panel-max-items", "2"]).unwrap();
        assert_eq!(cli.todo_panel_max_items, Some(2));
    }

    /// The status-line command and its interval are real flags, and an empty
    /// command clears a configured one rather than running a command that prints
    /// nothing.
    #[test]
    fn statusline_flags_parse_and_an_empty_command_clears() {
        let cli = Cli::try_parse_from([
            "hrdr",
            "--statusline-command",
            "hudr",
            "--statusline-interval-secs",
            "0",
        ])
        .unwrap();
        assert_eq!(cli.statusline_command.as_deref(), Some("hudr"));
        assert_eq!(cli.statusline_interval_secs, Some(0));

        let mut ui = UiConfig {
            statusline_command: Some("hudr".to_string()),
            ..Default::default()
        };
        let cli = Cli::try_parse_from(["hrdr", "--statusline-command", ""]).unwrap();
        ui.set_statusline_command(cli.statusline_command.unwrap());
        assert_eq!(ui.statusline_command, None);

        // Omitted flags leave the configured value alone.
        let cli = Cli::try_parse_from(["hrdr"]).unwrap();
        assert_eq!(cli.statusline_command, None);
        assert_eq!(cli.statusline_interval_secs, None);
    }

    /// `--statusbar-renderer` is a real flag: `native` selects the built-in
    /// layout, and the value round-trips into the UI config unvalidated here
    /// (`UiConfig::validate` warns about an unknown one, like the other enums).
    #[test]
    fn statusbar_renderer_flag_parses() {
        let cli = Cli::try_parse_from(["hrdr", "--statusbar-renderer", "native"]).unwrap();
        assert_eq!(cli.statusbar_renderer.as_deref(), Some("native"));
        let ui = UiConfig {
            statusbar_renderer: cli.statusbar_renderer,
            ..Default::default()
        };
        assert_eq!(
            hrdr_app::StatusBarRenderer::from_config(ui.statusbar_renderer.as_deref()),
            hrdr_app::StatusBarRenderer::Native
        );

        // Omitted leaves the configured value alone.
        let cli = Cli::try_parse_from(["hrdr"]).unwrap();
        assert_eq!(cli.statusbar_renderer, None);
    }

    /// The deprecated `--session-*-after` flags are GONE: only the
    /// `--retention-*` spellings parse, and the old ones are unknown arguments.
    #[test]
    fn deprecated_session_flags_no_longer_exist() {
        for flag in ["--session-compress-after", "--session-purge-after"] {
            let Err(err) = Cli::try_parse_from(["hrdr", flag, "1"]) else {
                panic!("{flag} must not parse — it is spelled `--retention-…` now");
            };
            assert_eq!(
                err.kind(),
                ErrorKind::UnknownArgument,
                "{flag} must be rejected as an unknown argument: {err}"
            );
        }
    }

    #[test]
    fn thinking_flag_parses_and_sets_ui_config() {
        let cli = Cli::try_parse_from(["hrdr", "--thinking"]).unwrap();
        assert!(cli.thinking);
        let mut ui = UiConfig::default();
        assert!(!ui.thinking);
        let (overrides, _) = super::apply_ui_flags(&mut ui, &cli);
        assert!(ui.thinking);
        assert_eq!(overrides.thinking, Some(true));

        let cli = Cli::try_parse_from(["hrdr"]).unwrap();
        assert!(!cli.thinking);
        let mut ui = UiConfig::default();
        let (overrides, _) = super::apply_ui_flags(&mut ui, &cli);
        assert!(!ui.thinking);
        assert_eq!(overrides.thinking, None);
    }

    #[tokio::test]
    async fn cli_model_flag_resolves_builtin_and_custom_acp_providers_without_api_key() {
        let cli = Cli::try_parse_from(["hrdr", "--model", "agy://gemini-4-neon-high"]).unwrap();
        let spec: hrdr_agent::ModelSpec = cli.model.as_deref().unwrap().parse().unwrap();
        let mut cfg = hrdr_agent::AgentConfig::default();
        let identity = super::settle_identity(&hrdr_agent::LastModels::default(), &[spec], &cfg)
            .expect("agy://gemini-4-neon-high settles");
        assert_eq!(identity.to_string(), "agy://gemini-4-neon-high");

        let resolved = cfg
            .resolve_provider(identity.provider().as_str())
            .expect("built-in agy preset resolves");
        assert!(resolved.acp.is_some());
        assert!(!resolved.remote);
        assert_ne!(
            hrdr_agent::provider_auth_state("agy", &resolved, None, None),
            hrdr_agent::ProviderAuthState::Missing
        );

        cfg.model = identity;
        cfg.base_url = resolved.base_url;
        cfg.api_key = None;
        assert!(
            super::startup_checks(&cfg, false).await.is_ok(),
            "startup_checks passes for ACP provider without API key or HTTP probe"
        );
    }
}

#[cfg(test)]
mod run_exit_tests {
    use super::*;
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
