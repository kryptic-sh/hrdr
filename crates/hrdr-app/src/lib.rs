//! `hrdr-app` — the UI-agnostic application core shared by hrdr's frontends.
//!
//! Logic that is identical regardless of how it's rendered lives here so the TUI
//! (`hrdr-tui`) and the headless runner share one implementation instead of each
//! reimplementing it. Today: the slash-command registry, alias resolution, and
//! "quit command" detection. More (help metadata is already here) moves in as
//! logic is found to be renderer-independent.

// Every test in this crate — including one written tomorrow by someone who read none
// of this — runs with `$HOME` and the XDG roots pointed at a throwaway directory. The
// `extern crate` is what links `hrdr-test-support`'s life-before-main ctor into this
// test binary; rustc drops a dependency nothing references, and a dropped ctor is a
// test writing the developer's real sessions. Do not remove it.
#[cfg(test)]
extern crate hrdr_test_support;

mod background;
mod commands;
mod completion;
mod config;
mod display;
mod effort;
pub mod error_log;
mod file_watch;
mod format;
mod history;
mod login;
mod model_theme;
mod palette;
mod pane;
mod recovery;
mod sessions;
mod status;
mod statusline;
mod subagents;
mod themes;
mod transcript;
mod util;
pub use background::*;
pub use commands::*;
pub use completion::*;
pub use config::*;
pub use display::*;
pub use effort::*;
// The module path stays for its functions: `error_log::global()` reads as what it
// is, where a bare `hrdr_app::global()` names nothing.
pub use error_log::{
    ErrorLog,
    Level,
    LogLocation,
    Record,
};
pub use file_watch::*;
pub use format::*;
// Code highlighting moved into the shared transcript core; re-export every
// moved public item so downstream `hrdr_app::…` uses keep compiling.
pub use history::*;
pub use hrdr_transcript::highlight::*;
pub use login::*;
pub use model_theme::*;
pub use palette::*;
pub use pane::{
    PaneRow,
    pane_row_marker,
    pane_rows,
};
pub use recovery::{
    Recovery,
    recover_refused,
};
// Session persistence and the pane conversation-management core moved into
// hrdr-agent (the core crate). Re-export every moved public item so downstream
// `hrdr_app::…` uses keep compiling.
pub use hrdr_agent::hub;
pub use hrdr_agent::{
    BackfillSpec,
    ChildTranscriptDir,
    DEFAULT_TAIL_RESUME_TURNS,
    MAX_SESSION_FILE_BYTES,
    OpenError,
    PersistedAcpSession,
    PersistedBackgroundTask,
    RESTART_TOOL_RESULT,
    Reservation,
    RetentionPolicy,
    SaveOutcome,
    Session,
    SessionBusy,
    SessionLock,
    SessionMeta,
    SessionRelativePath,
    SessionState,
    SessionStore,
    SessionUsage,
    TailTranscriptLoad,
    acquire_open_lock,
    acquire_session_lock,
    child_transcript_dir,
    list_sessions,
    list_sessions_in,
    mint_session,
    mint_session_in,
    read_transcript_prefix,
    read_transcript_tail,
    resolve_session,
    resolve_session_in,
    sanitize_name,
    save_session,
    save_session_in,
    session_file_path,
    session_name_from,
    session_transcript_path,
    sessions_dir,
    sweep_sessions,
    sweep_sessions_with_policy,
    sweep_sessions_with_policy_keeping,
    sweep_sessions_with_policy_keeping_in,
    unique_session_id,
};
pub use hrdr_agent::{
    MONTH_WINDOW_SECS,
    OpenRouterKeyUsage,
    PROVIDER_USAGE_HTTP_TIMEOUT,
    PeriodTotals,
    PrepaidBalance,
    ProviderAuthKind,
    ProviderBilling,
    ProviderUsageSnapshot,
    QuotaMeter,
    QuotaMeterStatus,
    QuotaPool,
    QuotaPoolState,
    QuotaReport,
    USAGE_LEDGER_MAX_BYTES,
    UsageLedgerEntry,
    UsageRoute,
    UsageSource,
    WEEK_WINDOW_SECS,
    aggregate_usage_ledger,
    aggregate_usage_ledger_at,
    apply_refusal_quota,
    collect_connected_provider_usage,
    fetch_deepseek_balance,
    fetch_openrouter_key_usage,
    record_usage_ledger_entry,
    record_usage_ledger_entry_at,
    usage_ledger_path,
};
pub use hrdr_agent::{
    Pane,
    PaneId,
    PaneSet,
    PaneStatus,
    PaneView,
};
pub use sessions::*;
pub use status::*;
// Named at the root: `payload` and `to_json` are far too generic to sit next to
// every other `hrdr_app` export.
pub use statusline::{
    QuotaBucket,
    StatusLinePayload,
    UsageExtras,
    payload as statusline_payload,
    quota_from_pools,
    quota_from_rate_limits,
    to_json as statusline_json,
};
pub use subagents::*;
pub use themes::*;
pub use transcript::*;
pub use util::*;

/// The slash commands, as `(name, one-line description)`. Frontends render this
/// however they like (a completion popup, a `/` menu, a help screen).
pub const SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/new", "start a fresh conversation (optional name)"),
    ("/compact", "summarize the conversation to reclaim context"),
    ("/resume", "resume a session (picker, or id/name)"),
    ("/rename", "rename the current session"),
    ("/model", "browse & switch model/provider (picker)"),
    ("/mode", "list or switch ACP session mode"),
    ("/acp", "forward a slash command to the active ACP provider"),
    ("/login", "set up a provider + API key (wizard)"),
    ("/theme", "switch theme (picker, name/path, reset)"),
    ("/cwd", "show or change working directory"),
    ("/tools", "list available tools"),
    ("/commands", "list custom :commands (prompt templates)"),
    ("/prompt", "show the rendered system prompt"),
    ("/guardrails", "list active shell guardrails"),
    (
        "/verbose",
        "expand every tool's output (on|off; bare toggles)",
    ),
    (
        "/thinking",
        "show model reasoning blocks (on|off; bare toggles)",
    ),
    ("/init", "analyze the project and write an AGENTS.md"),
    ("/grill-me", "interview me on a plan or design ([topic])"),
    ("/goal", "set a goal (bare shows; pause, resume, clear)"),
    ("/statusbar", "set status bar (none|truncate|wrap)"),
    ("/background", "list background commands, or one's output"),
    ("/errors", "recent warnings and errors (alias /log)"),
    ("/todo-ttl", "turns a finished todo stays shown"),
    ("/reload", "reload AGENTS.md + config"),
    ("/temp", "show or set temperature"),
    ("/effort", "reasoning effort (picker)"),
    ("/status", "session info"),
    (
        "/remote-control",
        "connect to remote-control hub (on|off|status)",
    ),
    (
        "/usage",
        "session & provider usage, quotas, and balances (alias /cost)",
    ),
    ("/doctor", "check health: endpoint, deps, config"),
    ("/find", "jump to text (or 'clear' to drop search)"),
    ("/next", "jump to next /find match"),
    ("/prev", "jump to previous /find match"),
    ("/export", "write transcript to a file ([--json] [file])"),
    ("/paste", "paste clipboard (file path → attach)"),
    ("/help", "list commands"),
    ("/exit", "quit"),
    // Aliases for users switching from other agents (resolved by resolve_alias).
    ("/clear", "alias of /new (optional name)"),
    ("/reset", "alias of /new"),
    ("/cd", "alias of /cwd"),
    ("/info", "alias of /status"),
    ("/continue", "alias of /resume"),
    ("/sessions", "alias of /resume"),
    ("/summarize", "alias of /compact"),
    ("/cost", "alias of /usage"),
    ("/health", "alias of /doctor"),
    ("/log", "alias of /errors"),
    ("/load", "alias of /resume"),
    ("/search", "alias of /find"),
    ("/previous", "alias of /prev"),
    ("/system", "alias of /prompt"),
    ("/rails", "alias of /guardrails"),
    ("/temperature", "alias of /temp"),
    ("/todos", "alias of /todo-ttl"),
    ("/todottl", "alias of /todo-ttl"),
];

/// Commands grouped by theme, for a readable help listing.
pub const HELP_GROUPS: &[(&str, &[&str])] = &[
    (
        "Session",
        &[
            "/new",
            "/resume",
            "/rename",
            "/compact",
            "/status",
            "/remote-control",
            "/find",
            "/next",
            "/prev",
        ],
    ),
    (
        "Model & sampling",
        &["/model", "/mode", "/acp", "/login", "/temp", "/effort"],
    ),
    (
        "Files & context",
        &[
            "/init",
            "/grill-me",
            "/goal",
            "/cwd",
            "/tools",
            "/background",
            "/verbose",
            "/thinking",
            "/paste",
        ],
    ),
    ("Reply", &["/export", "/usage"]),
    ("Appearance", &["/theme", "/statusbar", "/todo-ttl"]),
    (
        "Other",
        &[
            "/commands",
            "/reload",
            "/errors",
            "/help",
            "/doctor",
            "/exit",
        ],
    ),
];

/// The canonical names of every registered slash command (aliases resolved),
/// precomputed once — [`is_known_command`]'s membership set.
static KNOWN_COMMANDS: std::sync::OnceLock<std::collections::HashSet<String>> =
    std::sync::OnceLock::new();

/// Whether `cmd` (with or without the leading `/`; aliases welcome) is a
/// registered slash command at all — used by frontends to tell "command I
/// don't support" apart from "not a command, send it to the model".
pub fn is_known_command(cmd: &str) -> bool {
    let c = resolve_alias(cmd.trim().trim_start_matches('/'));
    KNOWN_COMMANDS
        .get_or_init(|| {
            SLASH_COMMANDS
                .iter()
                .map(|(n, _)| resolve_alias(n.trim_start_matches('/')))
                .collect()
        })
        .contains(&c)
}

/// Resolve a slash-command name to its canonical, lowercase form (aliases
/// included), so users coming from other agents can use familiar names and no
/// command cares how it was capitalized. Unrecognized names come back lowercased
/// and otherwise unchanged.
///
/// Lowercasing every name, not just the aliases, is what keeps `/Status` and
/// `/RESET` behaving alike: the alias arms matched case-insensitively while the
/// fall-through returned the original spelling, so `/RESET` reached `dispatch` as
/// `new` and worked, and `/Status` reached it as `Status` and did not.
pub fn resolve_alias(cmd: &str) -> String {
    let lower = cmd.to_ascii_lowercase();
    let canonical = match lower.as_str() {
        // Claude Code / aider names for starting over; /new is opencode's.
        "clear" | "reset" => "new",
        // aider/shell-style directory change.
        "cd" => "cwd",
        // hrdr's pre-Claude-style name for the session summary.
        "info" => "status",
        // opencode/Claude Code resume; /sessions is the picker too now.
        "continue" | "sessions" | "load" => "resume",
        // descriptive name for compaction.
        "summarize" | "summary" => "compact",
        // help variants. `/commands` is NOT one: it is the prompt-template
        // listing (`:name`), so it dispatches to itself.
        "?" => "help",
        // usage / health variants.
        "cost" => "usage",
        "health" => "doctor",
        // the diagnostics page's short name.
        "log" => "errors",
        "search" => "find",
        "previous" => "prev",
        "system" => "prompt",
        "rails" => "guardrails",
        "temperature" => "temp",
        "todos" | "todottl" => "todo-ttl",
        _ => return lower,
    };
    canonical.to_string()
}

/// The grouped, aligned `/help` body: a `Commands` header followed by each
/// `HELP_GROUPS` section with its commands and descriptions, only listing
/// commands `show` accepts — so a frontend's `/help` advertises exactly what
/// it supports (via [`CommandHost::supports_command`]). Groups
/// left empty are omitted. Frontends append their own keybinding "Tips:" tail
/// (those keys differ per frontend).
pub fn help_body_for(show: impl Fn(&str) -> bool) -> String {
    let desc = |name: &str| {
        SLASH_COMMANDS
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, d)| *d)
            .unwrap_or("")
    };
    // Column width from the longest command so long names (`/timestamps`)
    // never run into their descriptions.
    let width = HELP_GROUPS
        .iter()
        .flat_map(|(_, names)| names.iter())
        .map(|n| n.len())
        .max()
        .unwrap_or(0)
        + 2;
    let mut s = String::from("Commands");
    for (group, names) in HELP_GROUPS {
        let shown: Vec<&&str> = names.iter().filter(|n| show(n)).collect();
        if shown.is_empty() {
            continue;
        }
        s.push_str(&format!("\n\n{group}"));
        for name in shown {
            s.push_str(&format!("\n  {name:<width$}{}", desc(name)));
        }
    }
    s
}

/// Whether a submitted line is a common "quit the session" command, matched
/// across popular CLIs/REPLs/editors so users feel at home: bare `exit`/`quit`,
/// the `/exit` `/quit` `/bye` slash family, and vim's `:q` family.
pub fn is_quit_command(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "exit"
            | "quit"
            | "q"
            | "bye"
            | "exit()"
            | "quit()"
            | "/exit"
            | "/quit"
            | "/q"
            | "/bye"
            | "/stop"
            | ":q"
            | ":q!"
            | ":qa"
            | ":qa!"
            | ":wq"
            | ":x"
            | ":exit"
            | ":quit"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_resolve_to_canonical() {
        assert_eq!(resolve_alias("clear"), "new");
        assert_eq!(resolve_alias("RESET"), "new"); // case-insensitive
        assert_eq!(resolve_alias("cd"), "cwd");
        assert_eq!(resolve_alias("info"), "status");
        assert_eq!(resolve_alias("continue"), "resume");
        assert_eq!(resolve_alias("sessions"), "resume");
        assert_eq!(resolve_alias("summarize"), "compact");
        assert_eq!(resolve_alias("?"), "help");
        assert_eq!(resolve_alias("cost"), "usage");
        assert_eq!(resolve_alias("load"), "resume");
        assert_eq!(resolve_alias("search"), "find");
        assert_eq!(resolve_alias("previous"), "prev");
        assert_eq!(resolve_alias("system"), "prompt");
        assert_eq!(resolve_alias("rails"), "guardrails");
        assert_eq!(resolve_alias("temperature"), "temp");
        assert_eq!(resolve_alias("todos"), "todo-ttl");
        assert_eq!(resolve_alias("todottl"), "todo-ttl");
        assert_eq!(resolve_alias("model"), "model"); // unknown passes through
    }

    /// Every name resolves case-insensitively, not just the aliased ones — the
    /// half that used to fall through with its original spelling and then match
    /// no `dispatch` arm.
    #[test]
    fn canonical_names_resolve_case_insensitively_too() {
        assert_eq!(resolve_alias("CWD"), "cwd");
        assert_eq!(resolve_alias("Status"), "status");
        assert_eq!(resolve_alias("Model"), "model");
        assert_eq!(resolve_alias("HELP"), "help");
        // An unknown name is still unknown, just lowercased.
        assert_eq!(resolve_alias("Frobnicate"), "frobnicate");
        // …so the frontends' "did you mean a command?" check agrees.
        assert!(is_known_command("/Status"));
        assert!(is_known_command("/CWD"));
        assert!(!is_known_command("/Frobnicate"));
    }

    #[test]
    fn recognizes_common_quit_commands() {
        for cmd in [
            "exit",
            "quit",
            "q",
            "bye",
            "/exit",
            "/quit",
            "/bye",
            ":q",
            ":qa",
            ":wq",
            ":x",
            "EXIT",
            "  /quit  ",
        ] {
            assert!(is_quit_command(cmd), "{cmd:?} should quit");
        }
    }

    #[test]
    fn leaves_normal_messages_alone() {
        for msg in [
            "exit the loop early",
            "how do I quit vim?",
            "q1 results",
            "fix bye-bug",
        ] {
            assert!(!is_quit_command(msg), "{msg:?} should NOT quit");
        }
    }

    #[test]
    fn known_command_classification() {
        assert!(is_known_command("/new")); // alias entries count
        assert!(is_known_command("model"));
        assert!(!is_known_command("/frobnicate"));
    }

    #[test]
    fn every_help_group_command_exists() {
        // Guards against a help group referencing a command not in the registry.
        for (_, names) in HELP_GROUPS {
            for name in *names {
                assert!(
                    SLASH_COMMANDS.iter().any(|(n, _)| n == name),
                    "help group references unknown command {name}"
                );
            }
        }
    }
}
