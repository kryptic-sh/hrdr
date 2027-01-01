//! The command line: the `clap` types, the wordmark `--help` prints above them,
//! and how the display flags land on the UI config.

use clap::{
    Parser,
    Subcommand,
};
use hrdr_agent::AgentConfig;

use crate::run_exit::run_exit_help;
#[cfg(test)]
use crate::startup::{
    settle_identity,
    startup_checks,
};
use crate::{
    hub_cli,
    peer_cli,
    session_cli,
};

/// The `hrdr` wordmark: printed above `--help`, and animated in the TUI's
/// session header (passed to [`hrdr_tui::run`], which embeds no art of its own).
pub(crate) const LOGO_ART: &str = include_str!("../art.txt");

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
pub(super) struct Cli {
    /// Print the executable's build identity and exit.
    #[arg(long)]
    pub(super) build_info: bool,

    /// The model to run, as `provider://model` (`chatgpt://gpt-5.5`,
    /// `openrouter://deepseek/deepseek-chat`) — which also sets the provider's
    /// endpoint and key — or a bare model id (`gpt-5.5`), which is that model on
    /// the provider already in effect. Default: $HRDR_MODEL.
    #[arg(long, global = true, value_name = "PROVIDER://MODEL|MODEL")]
    pub(super) model: Option<String>,

    /// Use vim keybindings in the input pane (default: plain claude-style input).
    #[arg(long, global = true)]
    vim: bool,

    /// Path to an hjkl theme TOML for the TUI (default: bundled dark theme).
    #[arg(long, global = true)]
    theme: Option<String>,

    /// Follow the focused agent's model with a matching theme (default: off).
    #[arg(
        long = "follow-model-theme",
        global = true,
        conflicts_with = "no_follow_model_theme"
    )]
    follow_model_theme: bool,

    /// Don't follow the focused agent's model with a theme: the default.
    #[arg(
        long = "no-follow-model-theme",
        global = true,
        conflicts_with = "follow_model_theme"
    )]
    no_follow_model_theme: bool,

    /// Reasoning effort for reasoning models: minimal, low, medium, or high
    /// (sent as `reasoning_effort`; other values are status-bar labels only).
    #[arg(long, global = true)]
    pub(super) effort: Option<String>,

    /// Model for delegated sub-agents (the `agent` tool), as `provider://model` or
    /// a bare id (the main agent's provider, a cheaper model — Opus main + Sonnet
    /// subs). Defaults to the main model.
    #[arg(
        long = "subagent-model",
        global = true,
        value_name = "PROVIDER://MODEL|MODEL"
    )]
    pub(super) subagent_model: Option<String>,

    /// Run the main agent AS a named agent (a built-in like `explorer`/`planner`, a
    /// discovered `.claude`/`.opencode`/`.hrdr` agent file, or a `[[subagent]]`):
    /// adopt its system prompt, tool scope, model, and knobs.
    #[arg(long = "agent", global = true, value_name = "NAME")]
    pub(super) agent: Option<String>,

    /// Override the base memory directory (default `<XDG data>/memory`) — point
    /// hrdr at another tool's memory store. `projects/<cwd>/` + `global/` still
    /// apply beneath it.
    #[arg(long = "memory-dir", global = true, value_name = "DIR")]
    pub(super) memory_dir: Option<std::path::PathBuf>,

    /// Auto-compact on/off toggle (the trigger point is set by
    /// --compaction-reserved). Accepts `true`/`false` and, for backward
    /// compatibility, the old fractional spelling (`0.85` → on, `0` → off).
    #[arg(long, global = true)]
    pub(super) auto_compact: Option<String>,

    /// Where proactive compaction fires: a share of the model's context window
    /// (`50%`) or an absolute token count (`100000`). Unset leaves the configured
    /// value in force, or — with nothing configured — fires at 70% of a window of
    /// at least 200,000 tokens and at the context-full trigger below that.
    #[arg(
        long = "auto-compact-size",
        global = true,
        value_name = "PERCENT|TOKENS"
    )]
    pub(super) auto_compact_size: Option<String>,

    /// Tokens reserved below the context window before auto-compaction fires
    /// (default 16384); compaction triggers at context_window − this.
    #[arg(long, global = true)]
    pub(super) compaction_reserved: Option<u32>,

    /// Most read-only sub-agents that may run at once (unset = no total cap).
    #[arg(long, global = true, value_name = "N")]
    pub(super) max_readonly_subagents: Option<usize>,

    /// Most write-capable sub-agents that may run at once (unset = no total
    /// cap; a working tree takes one writer at a time regardless).
    #[arg(long, global = true, value_name = "N")]
    pub(super) max_write_subagents: Option<usize>,

    /// Filesystem confinement for this session: `write` (the default — reads
    /// unrestricted, writes confined to the working directory, temp/scratch,
    /// tool output and the package-manager caches), `read` (what read-only
    /// agents get: reads unrestricted, writes refused outside a private
    /// cache/temp root), `jail` (read-only tools only — no shell, no network,
    /// reads confined to the working directory; applies to every agent,
    /// write-capable included, for auditing code you do not trust), or `none`,
    /// also spelled `yolo` (no confinement). Overrides profile-declared
    /// `sandbox:` modes for main and delegated agents (built-in `prisoner`
    /// excepted).
    #[arg(long, global = true, value_name = "write|read|jail|none")]
    pub(super) sandbox: Option<String>,

    /// Trust the working directory for this process only: skip the trust
    /// question and the headless refusal, and record nothing in the trust store.
    #[arg(long, global = true, conflicts_with = "trust_always")]
    pub(super) trust: bool,

    /// Trust the working directory for this process and record it in the trust
    /// store, as the interactive prompt's trust answer does.
    #[arg(long = "trust-always", global = true, conflicts_with = "trust")]
    pub(super) trust_always: bool,

    // Plain comments, not the doc comment below: clap prints the doc comment
    // as `--help` text, and these asides explain the wording to a developer,
    // not the flag to a user.
    //
    // The "repeat" is load-bearing documentation, not a stylistic note: this is
    // the only place a user learns the flag can be given twice, and
    // `--sandbox-writable-root <PATH>` on its own reads as accepting exactly one.
    // It is repeatable rather than multi-valued because `hrdr` has a greedy
    // trailing positional for the startup command — a space-separated list would
    // swallow it — and because comma-splitting makes a directory named `foo,bar`
    // unrepresentable.
    //
    // The flag appends rather than replaces: using it to add one path would
    // otherwise silently break `cargo build`.
    /// Extra directory the agent may write to; repeat for more than one.
    ///
    /// Appends to the built-in package-manager caches and to
    /// `sandbox_writable_roots` in config; it never replaces them.
    #[arg(
        long = "sandbox-writable-root",
        global = true,
        value_name = "PATH",
        action = clap::ArgAction::Append
    )]
    pub(super) sandbox_writable_root: Vec<std::path::PathBuf>,

    /// Run without filesystem confinement (alias for `--sandbox none`).
    #[arg(long = "no-sandbox", global = true, conflicts_with = "sandbox")]
    pub(super) no_sandbox: bool,

    /// Run without filesystem confinement (alias for `--sandbox none`).
    #[arg(
        long = "yolo",
        global = true,
        conflicts_with_all = ["sandbox", "no_sandbox"]
    )]
    pub(super) yolo: bool,

    /// Prompt caching: off, on, or auto (default; on for remote endpoints).
    #[arg(long = "prompt-cache", global = true, value_name = "off|on|auto")]
    pub(super) prompt_cache: Option<String>,

    /// TCP socket address for the opportunistic remote peer listener (e.g.
    /// `0.0.0.0:9876` or `127.0.0.1:9876`). Default: off (`$HRDR_PEER_LISTEN_ADDR`).
    #[arg(long = "peer-listen-addr", global = true, value_name = "ADDR")]
    pub(super) peer_listen_addr: Option<std::net::SocketAddr>,

    /// Connect this session to the configured `[hub]` remote-control server on
    /// startup (`$HRDR_REMOTE_CONTROL`). Opt-in; off by default.
    #[arg(long = "remote-control", global = true)]
    pub(super) remote_control: bool,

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

    /// Pad the status line with a blank row above and below it. Default: the
    /// line sits flush against the input box and the bottom of the screen.
    #[arg(
        long = "statusline-padded",
        global = true,
        conflicts_with = "no_statusline_padded"
    )]
    statusline_padded: bool,

    /// Don't pad the status line: the default (flush against the input box).
    #[arg(
        long = "no-statusline-padded",
        global = true,
        conflicts_with = "statusline_padded"
    )]
    no_statusline_padded: bool,

    /// Transcript layout style: comfy (default; a blank pad row above and below
    /// every block) or compact (no blank pad rows at all).
    #[arg(
        long,
        global = true,
        value_name = "STYLE",
        value_parser = parse_layout_flag
    )]
    layout: Option<String>,

    /// Turns a completed TODO item stays visible before it's pruned (default 5).
    #[arg(long, global = true)]
    todo_ttl: Option<u64>,

    /// Active TODO rows before the more row (config `todo_panel_max_items`).
    #[arg(long, global = true)]
    todo_panel_max_items: Option<u16>,

    #[command(flatten)]
    pub(super) retention: RetentionCliArgs,

    /// Print shell completions to stdout and exit
    #[arg(long, value_enum, value_name = "SHELL", hide = true)]
    pub(super) completions: Option<CompletionShell>,

    /// Print the man page (troff) to stdout and exit
    #[arg(long, hide = true)]
    pub(super) man: bool,

    #[command(subcommand)]
    pub(super) command: Option<Command>,

    /// A command to run in the TUI as soon as it starts, exactly as if you had
    /// typed it into the input box: a slash command (`hrdr /new`, `hrdr /model`),
    /// a command (`hrdr :review src/lib.rs`), a shell escape (`hrdr '!git status'`),
    /// or a plain message to open the session with. Put flags *before* it — every
    /// word after it is part of the command.
    #[arg(trailing_var_arg = true, value_name = "COMMAND")]
    pub(super) input: Vec<String>,
}

#[derive(clap::Args, Debug, Clone, Copy, Default)]
pub(super) struct RetentionCliArgs {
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
    pub(super) fn apply(self, config: &mut AgentConfig) {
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
        follow_model_theme: cli
            .follow_model_theme
            .then_some(true)
            .or(cli.no_follow_model_theme.then_some(false)),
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
        statusline_padded: cli
            .statusline_padded
            .then_some(true)
            .or(cli.no_statusline_padded.then_some(false)),
        layout: cli.layout.clone(),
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
pub(super) fn apply_ui_flags(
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
        layout: overrides.layout.clone(),
        ..ui.clone()
    }
    .validate();
    (overrides, warnings)
}

/// Parse `--layout` onto its canonical config spelling. A flag is an explicit
/// choice for this run, so a value naming no style fails the launch with the
/// valid styles instead of falling back to the default one.
fn parse_layout_flag(value: &str) -> Result<String, String> {
    hrdr_app::LayoutStyle::parse_config(value)
        .map(|style| style.as_config_str().to_string())
        .ok_or_else(|| format!("invalid layout {value:?} (valid: comfy, compact)"))
}

/// Shells `--completions` can generate for: clap_complete's five core shells
/// plus nushell (separate generator crate). Mirrors gpur's packaging helpers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(super) enum CompletionShell {
    Bash,
    Zsh,
    Fish,
    Powershell,
    Elvish,
    Nushell,
}

impl CompletionShell {
    pub(super) fn generate(self, cmd: &mut clap::Command) {
        self.write(cmd, &mut std::io::stdout());
    }

    /// Write completions for `cmd` to `out`. `--completions` writes to stdout;
    /// tests capture the output instead.
    fn write(self, cmd: &mut clap::Command, out: &mut impl std::io::Write) {
        use clap_complete::Shell;
        // `clap_complete` emits a `hide = true` subcommand or arg like any
        // other, so the internal `__peer`, `__session`, `__acp-mcp-proxy`,
        // `--completions` and `--man` would land in the user's shell
        // completions. Only the root's hidden subcommands and args are dropped;
        // a hidden item nested inside a subcommand is not handled.
        //
        // The name, version and about are copied so the rebuilt root matches
        // the original; the args and subcommands are copied visible-only.
        // Version is not read by any shell generator; copying it keeps the
        // rebuilt root's version matching the original's.
        let full = &*cmd;
        let mut cmd = clap::Command::new(full.get_name().to_owned())
            .args(
                full.get_arguments()
                    .filter(|arg| !arg.is_hide_set())
                    .cloned(),
            )
            .subcommands(
                full.get_subcommands()
                    .filter(|sub| !sub.is_hide_set())
                    .cloned(),
            );
        if let Some(version) = full.get_version() {
            cmd = cmd.version(version.to_owned());
        }
        if let Some(about) = full.get_about() {
            cmd = cmd.about(about.clone());
        }
        let shell = match self {
            CompletionShell::Bash => Shell::Bash,
            CompletionShell::Zsh => Shell::Zsh,
            CompletionShell::Fish => Shell::Fish,
            CompletionShell::Powershell => Shell::PowerShell,
            CompletionShell::Elvish => Shell::Elvish,
            // Nushell is a different generator crate, so it generates separately.
            CompletionShell::Nushell => {
                clap_complete::generate(clap_complete_nushell::Nushell, &mut cmd, "hrdr", out);
                return;
            }
        };
        clap_complete::generate(shell, &mut cmd, "hrdr", out)
    }
}

#[derive(Subcommand)]
pub(super) enum Command {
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
    /// Run an ACP (Agent Client Protocol) v1 agent server over stdio.
    Acp,
    /// Run a stdio MCP (Model Context Protocol) server exposing hrdr sessions
    /// as tools.
    Mcp {
        /// Stop a session before its next model call once its estimated session
        /// spend (USD) reaches this cap.
        #[arg(long, value_name = "USD")]
        max_cost: Option<f64>,
        /// Cap on total USD spent across all live MCP sessions; a new session
        /// or turn is refused once the live total reaches it.
        #[arg(long, value_name = "USD")]
        mcp_max_cost_total: Option<f64>,
        /// Most live MCP sessions allowed at once (unset = uncapped).
        #[arg(long, value_name = "N")]
        mcp_max_sessions: Option<usize>,
        /// Seconds a detached session owner lingers after its turn ends with
        /// no attached client (default 60).
        #[arg(long, value_name = "SECS")]
        mcp_linger_secs: Option<u64>,
    },
    /// Run the central remote-control hub server (`Noise IK` node listener +
    /// HTTP/SSE client API).
    Hub(hub_cli::HubArgs),
    /// Cross-harness peer messaging helpers and stdio MCP adapter (internal).
    #[command(name = "__peer", hide = true)]
    Peer(peer_cli::PeerArgs),
    /// Detached session owner (internal).
    #[command(name = "__session", hide = true)]
    Session(session_cli::SessionArgs),
    /// Stdio MCP proxy forwarding to the loopback ACP MCP bridge (internal).
    #[command(name = "__acp-mcp-proxy", hide = true)]
    AcpMcpProxy,
}

impl Cli {
    /// CLI flags that shaped this process's `AgentConfig`, re-emitted for a
    /// detached session owner spawned by `hrdr mcp`.
    ///
    /// The owner loads config.toml and the environment itself; forwarding only
    /// these non-secret flags makes its base config match this process. Secrets
    /// (provider keys, headers) never travel through argv.
    pub(super) fn forwarded_config_args(&self) -> Vec<std::ffi::OsString> {
        use std::ffi::OsString;

        fn pair(args: &mut Vec<OsString>, flag: &str, value: impl Into<OsString>) {
            args.push(OsString::from(flag));
            args.push(value.into());
        }

        let mut args = Vec::new();
        if let Some(value) = &self.model {
            pair(&mut args, "--model", value);
        }
        if let Some(value) = &self.effort {
            pair(&mut args, "--effort", value);
        }
        if let Some(value) = &self.subagent_model {
            pair(&mut args, "--subagent-model", value);
        }
        if let Some(value) = &self.agent {
            pair(&mut args, "--agent", value);
        }
        if let Some(value) = &self.memory_dir {
            pair(&mut args, "--memory-dir", value.as_os_str());
        }
        if let Some(value) = &self.auto_compact {
            pair(&mut args, "--auto-compact", value);
        }
        if let Some(value) = &self.auto_compact_size {
            pair(&mut args, "--auto-compact-size", value);
        }
        if let Some(value) = self.compaction_reserved {
            pair(&mut args, "--compaction-reserved", value.to_string());
        }
        if let Some(value) = self.max_readonly_subagents {
            pair(&mut args, "--max-readonly-subagents", value.to_string());
        }
        if let Some(value) = self.max_write_subagents {
            pair(&mut args, "--max-write-subagents", value.to_string());
        }
        if let Some(value) = &self.sandbox {
            pair(&mut args, "--sandbox", value);
        }
        if self.no_sandbox {
            args.push(OsString::from("--no-sandbox"));
        }
        if self.yolo {
            args.push(OsString::from("--yolo"));
        }
        for root in &self.sandbox_writable_root {
            pair(&mut args, "--sandbox-writable-root", root.as_os_str());
        }
        if let Some(value) = &self.prompt_cache {
            pair(&mut args, "--prompt-cache", value);
        }
        if let Some(value) = self.peer_listen_addr {
            pair(&mut args, "--peer-listen-addr", value.to_string());
        }
        if self.remote_control {
            args.push(OsString::from("--remote-control"));
        }
        let retention = &self.retention;
        if let Some(value) = retention.retention_session_compress_after {
            pair(
                &mut args,
                "--retention-session-compress-after",
                value.to_string(),
            );
        }
        if let Some(value) = retention.retention_session_purge_after {
            pair(
                &mut args,
                "--retention-session-purge-after",
                value.to_string(),
            );
        }
        if let Some(value) = retention.retention_subagent_compress_after {
            pair(
                &mut args,
                "--retention-subagent-compress-after",
                value.to_string(),
            );
        }
        if let Some(value) = retention.retention_subagent_purge_after {
            pair(
                &mut args,
                "--retention-subagent-purge-after",
                value.to_string(),
            );
        }
        if let Some(value) = retention.retention_command_purge_after {
            pair(
                &mut args,
                "--retention-command-purge-after",
                value.to_string(),
            );
        }
        if let Some(value) = retention.retention_sweep_start_after {
            pair(
                &mut args,
                "--retention-sweep-start-after",
                value.to_string(),
            );
        }
        if let Some(value) = retention.retention_sweep_idle_after {
            pair(&mut args, "--retention-sweep-idle-after", value.to_string());
        }
        if let Some(value) = retention.retention_sweep_interval {
            pair(&mut args, "--retention-sweep-interval", value.to_string());
        }
        if let Some(value) = retention.retention_purge_named_sessions {
            pair(
                &mut args,
                "--retention-purge-named-sessions",
                value.to_string(),
            );
        }
        if let Some(value) = retention.retention_keep_recent {
            pair(&mut args, "--retention-keep-recent", value.to_string());
        }
        args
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

    /// `--trust` and `--trust-always` are accepted by the bare TUI, `hrdr run`
    /// and `hrdr models`, and together they are a usage error.
    #[test]
    fn trust_flags_parse_where_declared_and_conflict_with_each_other() {
        for argv in [
            vec!["hrdr", "--trust"],
            vec!["hrdr", "run", "--trust", "hi"],
            vec!["hrdr", "models", "--trust"],
        ] {
            let cli = Cli::parse_from(&argv);
            assert!(cli.trust, "{argv:?}");
            assert!(!cli.trust_always, "{argv:?}");
        }
        for argv in [
            vec!["hrdr", "--trust-always"],
            vec!["hrdr", "run", "--trust-always", "hi"],
            vec!["hrdr", "models", "--trust-always"],
        ] {
            let cli = Cli::parse_from(&argv);
            assert!(!cli.trust, "{argv:?}");
            assert!(cli.trust_always, "{argv:?}");
        }
        for argv in [
            vec!["hrdr", "--trust", "--trust-always"],
            vec!["hrdr", "run", "--trust", "--trust-always", "hi"],
            vec!["hrdr", "models", "--trust", "--trust-always"],
            vec!["hrdr", "run", "--trust-always", "--trust", "hi"],
        ] {
            assert!(
                Cli::try_parse_from(&argv).is_err(),
                "{argv:?} must conflict"
            );
        }
    }

    /// `hrdr run`'s trailing prompt swallows anything after its first word:
    /// `--trust` and `--sandbox jail` after the prompt are prompt text, not
    /// flags, so the refusal message says every flag goes before the prompt.
    #[test]
    fn flags_after_the_run_prompt_are_prompt_text() {
        let cli = Cli::parse_from(["hrdr", "run", "write it", "--trust"]);
        assert!(!cli.trust);
        assert!(!cli.trust_always);
        match cli.command {
            Some(Command::Run { prompt, .. }) => {
                assert_eq!(prompt.join(" "), "write it --trust")
            }
            _ => panic!("expected the run subcommand"),
        }
        let cli = Cli::parse_from(["hrdr", "run", "write it", "--sandbox", "jail"]);
        assert_eq!(cli.sandbox, None);
        match cli.command {
            Some(Command::Run { prompt, .. }) => {
                assert_eq!(prompt.join(" "), "write it --sandbox jail")
            }
            _ => panic!("expected the run subcommand"),
        }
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
    /// only; the TUI's startup notice cannot see the flags.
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
        use hrdr_agent::{
            ModelRef,
            ModelSpec,
        };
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
        use hrdr_agent::{
            LastModels,
            ModelRef,
            ModelSpec,
        };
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
        use hrdr_agent::{
            LastModels,
            ModelRef,
            ModelSpec,
        };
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

    /// Every shell `--completions` can generate for lists every visible
    /// subcommand plus one visible root option and one visible nested option,
    /// and none of the hidden items: `clap_complete` emits `hide = true` items
    /// like any other, so the generator filters them out itself.
    #[test]
    fn completions_offer_no_hidden_subcommands() {
        use clap::CommandFactory;
        let full = Cli::command();
        let visible: Vec<&str> = full
            .get_subcommands()
            .filter(|sub| !sub.is_hide_set())
            .map(|sub| sub.get_name())
            .collect();
        assert!(
            visible.contains(&"run") && visible.contains(&"models"),
            "the visible subcommand list is wrong: {visible:?}"
        );
        for shell in [
            CompletionShell::Bash,
            CompletionShell::Zsh,
            CompletionShell::Fish,
            CompletionShell::Powershell,
            CompletionShell::Elvish,
            CompletionShell::Nushell,
        ] {
            let mut out = Vec::new();
            shell.write(&mut Cli::command(), &mut out);
            let text = String::from_utf8(out).unwrap();
            for name in &visible {
                assert!(
                    text.contains(name),
                    "{shell:?} lost the subcommand {name}:\n{text}"
                );
            }
            // Fish spells options bare (`-l model`, ` model=` in the
            // optspecs) where the other shells write them as `--model`. The
            // optspecs entry is a positive control: if the fish generator
            // stops writing an optspecs entry at all, the ` completions=` and
            // ` man ` absence checks below would pass vacuously.
            let (root_option, nested_option, root_optspec) = match shell {
                CompletionShell::Fish => ("-l model ", "-l json ", Some(" model=")),
                _ => ("--model", "--json", None),
            };
            for option in [root_option, nested_option] {
                assert!(
                    text.contains(option),
                    "{shell:?} lost the option {option:?}:\n{text}"
                );
            }
            if let Some(optspec) = root_optspec {
                assert!(
                    text.contains(optspec),
                    "the fish optspecs lost {optspec:?}:\n{text}"
                );
            }
            let hidden: &[&str] = match shell {
                CompletionShell::Fish => &[
                    "__peer",
                    "__session",
                    "__acp-mcp-proxy",
                    "-l completions ",
                    "-l man ",
                    " completions=",
                    " man ",
                ],
                _ => &[
                    "__peer",
                    "__session",
                    "__acp-mcp-proxy",
                    "--completions",
                    "--man",
                ],
            };
            for item in hidden {
                assert!(
                    !text.contains(item),
                    "{shell:?} offers the hidden item {item:?}:\n{text}"
                );
            }
        }
    }

    /// `--help` is user-facing text: the maintainer asides about why
    /// `--sandbox-writable-root` is repeatable live in `//` comments, not the
    /// doc comment clap prints.
    #[test]
    fn help_prints_no_maintainer_asides() {
        use clap::CommandFactory;
        let help = Cli::command().render_long_help().to_string();
        assert!(
            help.contains("sandbox-writable-root"),
            "the flag is missing from --help:\n{help}"
        );
        // clap wraps the help text, so collapse whitespace before matching
        // phrases that span a line break.
        let flat = help.split_whitespace().collect::<Vec<_>>().join(" ");
        for wanted in ["repeat for more than one", "never replaces them"] {
            assert!(
                flat.contains(wanted),
                "--help lost the user-facing phrase {wanted:?}:\n{help}"
            );
        }
        for aside in [
            "load-bearing",
            "silently break",
            "greedy trailing positional",
            "comma-splitting",
            "multi-valued",
        ] {
            assert!(
                !flat.contains(aside),
                "--help prints the maintainer aside {aside:?}:\n{help}"
            );
        }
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

    /// `--statusline-padded` and its negative are real flags: the positive pads
    /// the row, `--no-statusline-padded` keeps it snug, neither leaves a
    /// configured value alone, and the pair cannot both be given.
    #[test]
    fn statusline_padded_flags_parse_and_round_trip_into_ui_config() {
        let cli = Cli::try_parse_from(["hrdr", "--statusline-padded"]).unwrap();
        let mut ui = UiConfig::default();
        assert!(!ui.statusline_padded, "snug is the default");
        let (overrides, _) = super::apply_ui_flags(&mut ui, &cli);
        assert!(ui.statusline_padded);
        assert_eq!(overrides.statusline_padded, Some(true));

        // A configured padded row is turned back off by the negative flag.
        let mut ui = UiConfig {
            statusline_padded: true,
            ..Default::default()
        };
        let cli = Cli::try_parse_from(["hrdr", "--no-statusline-padded"]).unwrap();
        let (overrides, _) = super::apply_ui_flags(&mut ui, &cli);
        assert!(!ui.statusline_padded);
        assert_eq!(overrides.statusline_padded, Some(false));

        // Omitted flags leave the configured value alone.
        let mut ui = UiConfig {
            statusline_padded: true,
            ..Default::default()
        };
        let cli = Cli::try_parse_from(["hrdr"]).unwrap();
        let (overrides, _) = super::apply_ui_flags(&mut ui, &cli);
        assert!(ui.statusline_padded);
        assert_eq!(overrides.statusline_padded, None);

        // Both spellings at once is refused rather than one silently winning.
        assert!(
            Cli::try_parse_from(["hrdr", "--statusline-padded", "--no-statusline-padded"]).is_err()
        );
    }

    /// `--follow-model-theme` and its negative are real flags: the positive
    /// turns model theme following on, `--no-follow-model-theme` turns a
    /// configured on back off, neither leaves a configured value alone, and the
    /// pair cannot both be given.
    #[test]
    fn follow_model_theme_flags_parse_and_round_trip_into_ui_config() {
        let cli = Cli::try_parse_from(["hrdr", "--follow-model-theme"]).unwrap();
        let mut ui = UiConfig::default();
        assert!(!ui.follow_model_theme, "off is the default");
        let (overrides, _) = super::apply_ui_flags(&mut ui, &cli);
        assert!(ui.follow_model_theme);
        assert_eq!(overrides.follow_model_theme, Some(true));

        // A configured on is turned back off by the negative flag.
        let mut ui = UiConfig {
            follow_model_theme: true,
            ..Default::default()
        };
        let cli = Cli::try_parse_from(["hrdr", "--no-follow-model-theme"]).unwrap();
        let (overrides, _) = super::apply_ui_flags(&mut ui, &cli);
        assert!(!ui.follow_model_theme);
        assert_eq!(overrides.follow_model_theme, Some(false));

        // Omitted flags leave the configured value alone.
        let mut ui = UiConfig {
            follow_model_theme: true,
            ..Default::default()
        };
        let cli = Cli::try_parse_from(["hrdr"]).unwrap();
        let (overrides, _) = super::apply_ui_flags(&mut ui, &cli);
        assert!(ui.follow_model_theme);
        assert_eq!(overrides.follow_model_theme, None);

        // Both spellings at once is refused rather than one silently winning.
        assert!(
            Cli::try_parse_from(["hrdr", "--follow-model-theme", "--no-follow-model-theme"])
                .is_err()
        );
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

    /// `--layout` takes one of the two style names, round-trips into the UI
    /// config as the canonical spelling, outranks a value the loaded config
    /// already carries, and refuses a typo rather than falling back.
    #[test]
    fn layout_flag_parses_round_trips_and_refuses_a_typo() {
        // Omitted: the config's own value stands.
        let cli = Cli::try_parse_from(["hrdr"]).unwrap();
        assert_eq!(cli.layout, None);
        let mut ui = UiConfig {
            layout: Some("compact".to_string()),
            ..Default::default()
        };
        let (overrides, _) = super::apply_ui_flags(&mut ui, &cli);
        assert_eq!(ui.layout.as_deref(), Some("compact"));
        assert_eq!(overrides.layout, None);

        // The flag outranks what the file and the environment resolved to.
        let cli = Cli::try_parse_from(["hrdr", "--layout", "compact"]).unwrap();
        let mut ui = UiConfig {
            layout: Some("comfy".to_string()),
            ..Default::default()
        };
        let (overrides, warnings) = super::apply_ui_flags(&mut ui, &cli);
        assert_eq!(ui.layout.as_deref(), Some("compact"));
        assert_eq!(overrides.layout.as_deref(), Some("compact"));
        assert!(warnings.is_empty(), "{warnings:?}");

        // The style parser's case and padding apply, and the stored value is
        // the canonical spelling.
        let cli = Cli::try_parse_from(["hrdr", "--layout", " COMFY "]).unwrap();
        let mut ui = UiConfig {
            layout: Some("compact".to_string()),
            ..Default::default()
        };
        super::apply_ui_flags(&mut ui, &cli);
        assert_eq!(ui.layout.as_deref(), Some("comfy"));

        // A value naming no style is refused by the flag itself, naming both.
        let Err(err) = Cli::try_parse_from(["hrdr", "--layout", "tight"]) else {
            panic!("a typo'd style must not parse");
        };
        let text = err.to_string();
        assert!(
            text.contains("comfy, compact"),
            "the refusal names the valid styles: {text}"
        );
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
