use std::io::{BufWriter, Write as _};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, BufReader};

use crate::{Tool, ToolContext};

use super::{BASH_LINE_CAP, DEFAULT_TOOL_TIMEOUT_SECS};

// ---- shell ----

/// The shell interpreter this session runs commands through, resolved once from
/// `PATH`: `bash` first everywhere — Git Bash on Windows — then PowerShell on
/// Windows, then POSIX `sh`. The model is told which one it has (see
/// [`Shell::tool_description`]) so it can write for the real dialect.
///
/// **This enum is the single seam for shell support.** Everything that differs
/// between shells lives on it: how the interpreter is invoked, how an argument
/// is quoted for it, what the model is told it has. Callers spawn through
/// [`Shell::command`] and quote through [`Shell::quote`] rather than assembling
/// a program name and `-c` themselves — so adding a dialect means adding a
/// variant and filling in these methods, with no caller left branching on which
/// shell it got.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Shell {
    Bash,
    Posix,
    PowerShell,
}

impl Shell {
    /// Resolve the session's shell, and **only if it actually runs**. `bash`
    /// comes first on every platform (on Windows, Git Bash — never the WSL
    /// launcher; see `Shell::resolved`); Windows then falls back to PowerShell,
    /// and every platform finally to POSIX `sh`. `None` when no supported shell
    /// can run.
    ///
    /// Existence on `PATH` is not enough, and Windows is why. `C:\Windows\System32\
    /// bash.exe` is the **WSL launcher**, which exists on a stock install whether or
    /// not a distro does — so `which("bash")` succeeds, every command then fails with
    /// a UTF-16 error message and a non-zero exit, and the failure names neither WSL
    /// nor hrdr. It shadows Git Bash on `PATH`, so the machine looks shell-less while
    /// a working Windows-native shell is available.
    ///
    /// So each candidate is *probed* — `<shell> <args> "exit 0"` must succeed — and
    /// the answer is cached for the process, because this costs a subprocess and the
    /// answer cannot change under a running session.
    pub fn detect() -> Option<Shell> {
        Self::available().first().copied()
    }

    /// Every supported shell that runs on this machine, in preference order —
    /// the default ([`Shell::detect`]) first. The `shell` tool offers all of
    /// them, so a command can be written for whichever dialect suits it.
    pub fn available() -> &'static [Shell] {
        static SHELLS: std::sync::OnceLock<Vec<Shell>> = std::sync::OnceLock::new();
        SHELLS.get_or_init(|| {
            #[cfg(windows)]
            const CANDIDATES: &[Shell] = &[Shell::Bash, Shell::PowerShell, Shell::Posix];
            #[cfg(not(windows))]
            const CANDIDATES: &[Shell] = &[Shell::Bash, Shell::Posix];
            let shells: Vec<Shell> = CANDIDATES.iter().copied().filter(|s| s.runs()).collect();
            // Git for Windows' `sh` is its bash under another name (often a
            // launcher for the same `bash.exe`), so beside Git Bash it is no
            // second dialect — only a fallback where Git Bash is missing.
            if cfg!(windows) && shells.contains(&Shell::Bash) {
                return shells
                    .into_iter()
                    .filter(|&shell| shell != Shell::Posix)
                    .collect();
            }
            shells
        })
    }

    /// The name a caller selects this shell by — the `shell` tool's `shell`
    /// argument.
    pub fn name(self) -> &'static str {
        match self {
            Shell::Bash => "bash",
            Shell::Posix => "sh",
            Shell::PowerShell => "powershell",
        }
    }

    /// Whether this shell is on `PATH` **and** can run a trivial command.
    ///
    /// `exit 0` rather than `true`: it needs no external binary, so a shell whose
    /// `PATH` is broken still answers honestly about itself. Stdio is nulled — a
    /// probe must not print to the terminal a TUI owns — and any spawn error, any
    /// signal, any non-zero status all read the same: not usable.
    fn runs(self) -> bool {
        let Some(executable) = self.resolved() else {
            return false;
        };
        std::process::Command::new(executable)
            .args(self.invoke_args())
            .arg("exit 0")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// The interpreter program name.
    pub fn program(self) -> &'static str {
        match self {
            Shell::Bash => "bash",
            Shell::Posix => "sh",
            Shell::PowerShell => "powershell.exe",
        }
    }

    /// The arguments that precede the command string. Separate from
    /// [`Shell::program`] because it is not universally `-c`.
    pub(crate) fn invoke_args(self) -> &'static [&'static str] {
        match self {
            Shell::Bash | Shell::Posix => &["-c"],
            Shell::PowerShell => &["-NoProfile", "-NonInteractive", "-Command"],
        }
    }

    /// The interpreter as spawned: [`Shell::program`] resolved through `PATH` once
    /// per process (see [`crate::proc::resolve_program`] for why a bare name is
    /// not good enough on Windows). Falls back to the bare program name, which
    /// then fails to spawn, when [`Shell::resolved`] found nothing.
    pub(crate) fn executable(self) -> &'static std::ffi::OsStr {
        self.resolved()
            .unwrap_or_else(|| std::ffi::OsStr::new(self.program()))
    }

    /// The interpreter this shell runs as, or `None` when this machine has none.
    ///
    /// On Windows `bash` means Git Bash, and only Git Bash: the `bash.exe` under
    /// `System32` or `WindowsApps` is the WSL launcher, which runs commands in a
    /// Linux distribution with Linux paths — a different machine, as far as the
    /// working directory is concerned. See [`git_bash`].
    fn resolved(self) -> Option<&'static std::ffi::OsStr> {
        static BASH: std::sync::OnceLock<Option<std::ffi::OsString>> = std::sync::OnceLock::new();
        static POSIX: std::sync::OnceLock<Option<std::ffi::OsString>> = std::sync::OnceLock::new();
        static POWERSHELL: std::sync::OnceLock<Option<std::ffi::OsString>> =
            std::sync::OnceLock::new();
        let resolved = match self {
            Shell::Bash => &BASH,
            Shell::Posix => &POSIX,
            Shell::PowerShell => &POWERSHELL,
        };
        resolved
            .get_or_init(|| {
                #[cfg(windows)]
                if self == Shell::Bash {
                    return git_bash().map(std::ffi::OsString::from);
                }
                Some(crate::proc::resolve_program(self.program(), None))
            })
            .as_deref()
    }

    fn powershell_prelude() -> &'static str {
        "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); \
         $OutputEncoding = [Console]::OutputEncoding; \
         $PSDefaultParameterValues['Out-File:Encoding'] = 'utf8'; \
         $PSDefaultParameterValues['Set-Content:Encoding'] = 'utf8'; \
         $PSDefaultParameterValues['Add-Content:Encoding'] = 'utf8'"
    }

    /// A `Command` that runs `command` through this shell. Nothing else is
    /// configured — the caller owns cwd, stdio, timeouts and process groups.
    pub fn command(self, command: &str) -> tokio::process::Command {
        let invocation = self.invocation(command);
        let mut cmd = tokio::process::Command::new(self.executable());
        cmd.args(&invocation.args);
        invocation.set_env(&mut cmd);
        cmd
    }

    /// How this shell is handed `command` on this platform. On Windows `bash`
    /// and `sh` are MSYS programs (Git Bash), and the command travels in
    /// [`SHELL_COMMAND_VAR`] rather than on the command line: see
    /// [`MSYS_COMMAND_ARG`] for why.
    pub(crate) fn invocation(self, command: &str) -> ShellInvocation {
        self.invocation_with(command, cfg!(windows))
    }

    /// [`Shell::invocation`] with the platform choice made by the caller, so
    /// the Windows form can be run by a real shell on every platform's tests.
    fn invocation_with(self, command: &str, through_env: bool) -> ShellInvocation {
        let mut args: Vec<String> = self.invoke_args().iter().map(|a| a.to_string()).collect();
        let env = match self {
            Shell::PowerShell => {
                args.push(format!("{}; {command}", Self::powershell_prelude()));
                Vec::new()
            }
            Shell::Bash | Shell::Posix if through_env => {
                args.push(MSYS_COMMAND_ARG.to_string());
                vec![
                    (SHELL_COMMAND_VAR, command.to_string()),
                    (SHELL_SCRIPT_VAR, MSYS_COMMAND_SCRIPT.to_string()),
                ]
            }
            Shell::Bash | Shell::Posix => {
                args.push(command.to_string());
                Vec::new()
            }
        };
        ShellInvocation { args, env }
    }

    /// `s` quoted so this shell treats it as one literal argument.
    ///
    /// POSIX single-quoting (`'` -> `'\''`): inside single quotes nothing is
    /// live — no expansion, no escape character, no word splitting. A dialect
    /// with different rules (PowerShell doubles `'` and has no `'\''` form)
    /// overrides here rather than at the call sites.
    pub fn quote(self, s: &str) -> String {
        match self {
            Shell::Bash | Shell::Posix => format!("'{}'", s.replace('\'', r"'\''")),
            Shell::PowerShell => format!("'{}'", s.replace('\'', "''")),
        }
    }

    /// The `shell` tool description handed to the model — it names the actual
    /// interpreter, so the model writes for the shell it really has.
    pub fn tool_description(self) -> &'static str {
        match self {
            Shell::Bash => BASH_DESC,
            Shell::Posix => SH_DESC,
            Shell::PowerShell => POWERSHELL_DESC,
        }
    }

    /// How the prompt's Environment block names this shell.
    pub fn env_label(self) -> &'static str {
        match self {
            Shell::Bash => "bash",
            Shell::Posix => "sh (POSIX — avoid bashisms)",
            Shell::PowerShell => "PowerShell (Windows native)",
        }
    }

    /// Whether the general shell guidance (written for bash) needs the extra
    /// "avoid bashisms" pitfall note.
    pub fn needs_posix_caveat(self) -> bool {
        match self {
            Shell::Posix => true,
            Shell::Bash | Shell::PowerShell => false,
        }
    }

    /// Whether the shell's language is PowerShell rather than a POSIX dialect.
    pub fn is_powershell(self) -> bool {
        matches!(self, Shell::PowerShell)
    }
}

/// Git Bash on this machine, if there is one.
///
/// First a `bash` on `PATH` that is not a WSL launcher. Failing that, the one
/// that ships with the Git on `PATH`: `git --exec-path` names Git's own install
/// (`<git>\mingw64\libexec\git-core`), however it was installed or shimmed, and
/// its `bash.exe` sits in `<git>\bin`. Only a few levels up are searched, so an
/// unrelated `bin\bash.exe` near the drive root is never mistaken for it.
#[cfg(windows)]
fn git_bash() -> Option<std::path::PathBuf> {
    /// Levels above `git --exec-path` that may hold Git's `bin` directory.
    const EXEC_PATH_DEPTH: usize = 4;

    if let Ok(found) = which::which_all_global("bash") {
        let mut found = found;
        if let Some(bash) = found.find(|path| !is_wsl_launcher(path)) {
            return Some(bash);
        }
    }
    let output = std::process::Command::new(crate::proc::resolve_program("git", None))
        .arg("--exec-path")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let exec_path = std::path::PathBuf::from(String::from_utf8(output.stdout).ok()?.trim());
    exec_path
        .ancestors()
        .take(EXEC_PATH_DEPTH)
        .map(|dir| dir.join("bin").join("bash.exe"))
        .find(|bash| bash.is_file())
}

/// Whether `path` is one of the WSL launchers Windows puts on `PATH` as
/// `bash.exe`: the one in the system directory, or the app execution alias
/// under `WindowsApps`.
#[cfg(windows)]
fn is_wsl_launcher(path: &std::path::Path) -> bool {
    let lower = path.to_string_lossy().to_lowercase();
    let in_system_dir = std::env::var_os("SystemRoot").is_some_and(|root| {
        let root = root.to_string_lossy().to_lowercase();
        ["system32", "sysnative", "syswow64"]
            .iter()
            .any(|dir| lower.starts_with(&format!("{root}\\{dir}\\")))
    });
    in_system_dir || lower.contains("\\microsoft\\windowsapps\\")
}

/// The environment variable a command travels in to an MSYS shell on Windows
/// ([`MSYS_COMMAND_ARG`]).
pub(crate) const SHELL_COMMAND_VAR: &str = "HRDR_SHELL_COMMAND";

/// The environment variable that carries [`MSYS_COMMAND_SCRIPT`].
const SHELL_SCRIPT_VAR: &str = "HRDR_SHELL_SCRIPT";

/// The `-c` argument an MSYS shell (Git Bash) is given on Windows: it runs
/// [`MSYS_COMMAND_SCRIPT`] out of [`SHELL_SCRIPT_VAR`], and exits with a status
/// of its own rather than a silent success when that variable never arrived.
///
/// The command does not go on the command line because the MSYS runtime
/// splits its own (`build_argv` in msys2-runtime's `winsup/cygwin/dcrt0.cc`),
/// and that cannot carry an arbitrary command. With globbing on, its default,
/// `globify` reads `\\` and `\"` inside quotes as escapes, where
/// `Command::arg` quotes for the C runtime and leaves `\\` alone. Read from that
/// source, not observed: `globify` also copies the argument through `glob`,
/// whose pattern buffer is `MAXPATHLEN` long, and the copy stops at its end.
/// With `MSYS=noglob`, `quoted` strips the quotes and honours no escape at all,
/// so no `"` inside an argument survives.
///
/// So this argument holds none of what either mode reads: no `"`, `'` or `\`,
/// and no glob character outside the braces, which the quotes protect. Its
/// spaces make `Command::arg` wrap it in quotes, which both modes strip, and
/// (read from the source) inside those quotes `globify` treats the braces
/// literally, though they are among the characters that make it run. The
/// unquoted expansion splits the script on its single spaces, and `eval` joins
/// the fields back with single spaces, which is the script again: it has no
/// other whitespace and no glob character for pathname expansion to act on,
/// and bash (which Git's `sh` also is) ignores an `IFS` in the environment;
/// POSIX lets another `sh` honour it.
const MSYS_COMMAND_ARG: &str = "eval ${HRDR_SHELL_SCRIPT:-exit 125}";

/// The script [`MSYS_COMMAND_ARG`] runs: it copies the command out of
/// [`SHELL_COMMAND_VAR`] into an unexported shell variable, unsets both
/// environment variables so no child inherits them, and `eval`s the copy.
///
/// What a command sees differently from a plain `-c`: a syntax error is
/// reported by `eval:` where it said `-c:`; `$_` starts as `HRDR_SHELL_SCRIPT`
/// rather than the shell's path; the shell variable `hrdr_shell_command` is set
/// (`set` lists it, and `set -u` no longer refuses it); a command starting with
/// `-` is refused by `eval` as an invalid option rather than by bash as one;
/// and under `allexport` (`SHELLOPTS=allexport`, or `set -a` in `BASH_ENV`)
/// the copy is itself exported, so children inherit the whole command. Undoing
/// that would need a `case $- in` pattern, a glob character this script cannot
/// hold, or the copy kept in `$1`, which every command would see in `$#`.
/// `$0`, `$#`, `$LINENO` and the line numbers in errors are the command's own.
/// Copying and `unset`, rather than bash's `export -n`, keeps the script POSIX,
/// and keeps the unset out of the `eval` of the command, where a syntax error
/// on the command's first line would echo it.
const MSYS_COMMAND_SCRIPT: &str = r#"hrdr_shell_command=$HRDR_SHELL_COMMAND; unset HRDR_SHELL_COMMAND HRDR_SHELL_SCRIPT; eval "$hrdr_shell_command""#;

/// What a shell is handed for one command ([`Shell::invocation`]): the
/// arguments after its program, and the environment variables the command
/// travels in, where it does.
pub(crate) struct ShellInvocation {
    pub(crate) args: Vec<String>,
    env: Vec<(&'static str, String)>,
}

impl ShellInvocation {
    /// Set the environment the invocation needs on `cmd`, whichever program
    /// `cmd` starts: a wrapper that spawns the shell passes it on by
    /// inheritance.
    pub(crate) fn set_env(&self, cmd: &mut tokio::process::Command) {
        for (key, value) in &self.env {
            cmd.env(key, value);
        }
    }
}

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

const BASH_DESC: &str = "Run a shell command via `bash -c` in the working directory. Use for build, test, \
     git, and anything without a dedicated tool. Output is captured and length-bounded. \
     Each call starts fresh in the working directory (you are already there — no need \
     to `cd` to it). If you need to change dir, chain it (`cd sub && …`) or use paths \
     from the cwd; `cd` does NOT persist between calls. \
     Git: stage explicit paths (`git add <file> …`); blanket staging, force-push, \
     hook-skipping, and destructive commands are rejected.";

const SH_DESC: &str = "Run a shell command via `sh -c` — this session's shell is POSIX `sh`, NOT bash, so \
     avoid bash-only syntax (`[[ … ]]`, arrays, `source`, `set -o pipefail`, `<(…)`). \
     Use for build, test, git, and anything without a dedicated tool. Output is captured \
     and length-bounded. Each call starts fresh in the working directory (you are already \
     there — no need to `cd` to it). If you need to change dir, chain it (`cd sub && …`) \
     or use paths from the cwd; `cd` does NOT persist between calls. Git: stage explicit \
     paths (`git add <file> …`); blanket staging, force-push, hook-skipping, and \
     destructive commands are rejected.";

const POWERSHELL_DESC: &str = "Run a shell command via Windows PowerShell (`powershell.exe -NoProfile \
     -NonInteractive -Command`) in the working directory. Use PowerShell syntax, not POSIX shell \
     syntax: environment variables are `$env:NAME`, command chaining uses `;` or explicit \
     `if ($LASTEXITCODE -eq 0) { ... }`, and common Windows tools may be `.cmd` shims. Use for \
     build, test, git, and anything without a dedicated tool. Output is captured and \
     length-bounded. Each call starts fresh in the working directory; `Set-Location` does NOT \
     persist between calls. Git: stage explicit paths (`git add <file> ...`); blanket staging, \
     force-push, hook-skipping, and destructive commands are rejected.";

/// Byte index of the last **top-level** `|` in `command`: a pipe that is outside
/// single/double quotes and is not half of a `||`. Deliberately a lexer-lite
/// scan rather than a shell parser — but quote-aware, because the motivating
/// command is `cargo nextest run | grep -E 'Summary|FAIL'`, whose *only* real
/// pipe precedes a quoted one. A naive `rfind('|')` splits it inside the pattern
/// and every heuristic built on it misfires. `None` when there is no pipeline.
fn last_top_level_pipe(command: &str) -> Option<usize> {
    let bytes = command.as_bytes();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut last = None;
    while i < bytes.len() {
        match bytes[i] {
            // A backslash escapes the next byte everywhere except inside single
            // quotes, where it is literal.
            b'\\' if !in_single => i += 1,
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'|' if !in_single && !in_double => {
                if bytes.get(i + 1) == Some(&b'|') {
                    i += 1; // `||` is an or-operator, not a pipeline stage
                } else {
                    last = Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    last
}

/// The command's final pipeline stage (everything after the last top-level `|`),
/// trimmed. `None` when the command is not a pipeline.
fn pipeline_tail(command: &str) -> Option<&str> {
    last_top_level_pipe(command).map(|at| command[at + 1..].trim())
}

/// The command with its final pipeline stage stripped — the expensive half of
/// `cargo nextest run | grep FAIL`. The whole command when there is no pipeline.
/// Used as the identity for the spool-reuse nudge, so re-running the same work
/// under a different trailing filter is recognized as the same work.
pub(crate) fn base_command(command: &str) -> &str {
    match last_top_level_pipe(command) {
        Some(at) => command[..at].trim(),
        None => command.trim(),
    }
}

/// True when the command's last pipeline stage is a grep. `grep` exits 1 purely
/// because nothing matched, which is not a failure of anything upstream — see
/// [`GREP_TAIL_NOTE`].
fn has_grep_tail(command: &str) -> bool {
    let Some(tail) = pipeline_tail(command) else {
        return false;
    };
    let Some(word) = tail.split_whitespace().next() else {
        return false;
    };
    let program = word.rsplit('/').next().unwrap_or(word);
    matches!(program, "grep" | "egrep" | "fgrep" | "rg")
}

/// Appended when a pipeline ending in `grep` exits 1 with nothing on stdout.
///
/// `[exit status: 1]` on `cargo nextest run … | grep -E 'Summary|FAIL'` means
/// *grep* found no match — the suite may well have passed. Read as a build
/// failure it costs the whole suite again: one observed session re-ran 5,289
/// tests six times, varying only the grep.
const GREP_TAIL_NOTE: &str = "note: the trailing grep matched nothing (exit 1 is grep's no-match, \
                              not necessarily a failure of the earlier command)";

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
}

/// Ring-buffer cap on a background command's live `log` in the registry so a
/// noisy detached command cannot grow memory without bound while still showing
/// live progress.
const COMMAND_LOG_MAX_BYTES: usize = 64 * 1024;

/// Cap on the delivered result for a background command — matches
/// `BACKGROUND_REPORT_MAX_BYTES`. Applied to `bg_ctx.max_output` before
/// `run_streamed_command` runs so truncation happens once and the
/// `overflow_preview` spool pointer is never cut out of the middle.
const COMMAND_REPORT_MAX_BYTES: usize = 24_000;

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
                                immediately; you are woken with its output and exit status when \
                                it finishes. Use false when you need the result before \
                                continuing, true when you can work on something else while \
                                waiting."
            },
            "type": {
                "type": "string",
                "enum": ["normal", "watch", "verify"],
                "default": "normal",
                "description": "UX label for a background command: normal (default), watch \
                                (something you are waiting on), or verify (a CI gate check)."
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

/// Prompt the interactive user for one-shot approval of a command that tripped
/// an [`crate::GuardrailAction::Ask`] guardrail. Fails closed whenever no
/// interactive user is attached, the channel closes, or the user picks anything
/// other than [`GUARDRAIL_APPROVAL_ALLOW_ONCE`].
async fn request_guardrail_approval(
    command: &str,
    reason: &str,
    ask: Option<&crate::AskQueue>,
) -> Result<()> {
    let Some(queue) = ask else {
        bail!(
            "command blocked (requires interactive user approval, but no interactive user is \
             attached): {reason}"
        );
    };
    let question = format!("Allow destructive shell command?\n`{command}`\n\nReason: {reason}");
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    queue
        .send(crate::AskRequest {
            question,
            options: vec![
                GUARDRAIL_APPROVAL_DENY.to_string(),
                GUARDRAIL_APPROVAL_ALLOW_ONCE.to_string(),
            ],
            reply: reply_tx,
        })
        .map_err(|_| {
            anyhow::anyhow!("command blocked (interactive approval channel closed): {reason}")
        })?;
    match reply_rx.await {
        Ok(crate::AskReply::Chosen { option: 2, text })
            if text == GUARDRAIL_APPROVAL_ALLOW_ONCE =>
        {
            Ok(())
        }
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
        reject_timeout_ms(&args)?;
        let missing_description = !has_usable_description(&args);
        let a: ShellArgs = crate::tool_args("shell", args)?;
        let shell = self.select(a.shell.as_deref())?;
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
                    request_guardrail_approval(&a.command, verdict.message, ctx.ask.as_ref())
                        .await?;
                }
            }
        }
        let mut cmd = crate::sandbox::sandboxed_shell_command(
            shell,
            &a.command,
            &ctx.sandbox,
            &ctx.sandbox_notices,
            ctx.unix_style_paths,
        );
        cmd.current_dir(&ctx.cwd);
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
                    tool_id: ctx.call_id.clone(),
                },
            );
            let type_label = a.command_type.as_str();
            let id = started.id;
            let preview = started.preview;
            let mut ack = format!(
                "started background command #{id} ({type_label}) — running `{preview}`; you'll \
                 be woken with its output and exit status when it finishes. Cancel with \
                 `agent_cancel {id}`."
            );
            if missing_description {
                ack.push('\n');
                ack.push_str(MISSING_DESCRIPTION_NOTE);
            }
            return Ok(ack);
        }
        // `shell` reports the output and lets the model judge the exit code, so
        // the run's `passed` flag is only used below for the ledger and notes
        // (see [`CommandRun`]).
        let run = run_streamed_command(cmd, &a.command, timeout, a.keep_ansi, ctx).await;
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

/// Append live output to a background command's `log`, ring-buffered to
/// [`COMMAND_LOG_MAX_BYTES`] so a noisy command cannot grow memory without
/// bound.
fn append_background_log(
    tasks: &std::sync::Mutex<Vec<crate::BackgroundTask>>,
    id: u64,
    chunk: &str,
) {
    let mut v = tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(entry) = v.iter_mut().find(|t| t.id == id) else {
        return;
    };
    if chunk.len() > COMMAND_LOG_MAX_BYTES {
        let mut start = chunk.len() - COMMAND_LOG_MAX_BYTES;
        while !chunk.is_char_boundary(start) {
            start += 1;
        }
        entry.log = chunk[start..].to_string();
        return;
    }
    if entry.log.len().saturating_add(chunk.len()) > COMMAND_LOG_MAX_BYTES {
        let keep = COMMAND_LOG_MAX_BYTES.saturating_sub(chunk.len());
        let mut start = entry.log.len().saturating_sub(keep);
        while start < entry.log.len() && !entry.log.is_char_boundary(start) {
            start += 1;
        }
        entry.log = entry.log[start..].to_string();
    }
    entry.log.push_str(chunk);
}

/// A command to run detached: everything [`start_background_command`] needs
/// besides the [`ToolContext`] whose registry it lands in.
pub struct BackgroundCommand {
    /// The configured process — sandboxed by `shell`, unconfined for a
    /// user-typed `!command`.
    pub cmd: tokio::process::Command,
    /// The command string as written, for the label and the wake report.
    pub command: String,
    pub timeout: Duration,
    /// The deadline the caller asked for, when the tool timeout floor raised it
    /// (see `crate::floored_timeout_secs`); reported in the result.
    pub raised_from: Option<u64>,
    pub keep_ansi: bool,
    /// Panel classification (`normal`, `watch` or `verify`).
    pub command_type: crate::ShellCommandType,
    /// The tool call that started it, so the panel can jump to that call.
    pub tool_id: Option<String>,
}

/// What [`start_background_command`] hands back.
pub struct StartedBackgroundCommand {
    /// Registry id: the panel row, `/background <id>`, the wake notice.
    pub id: u64,
    /// The one-line command preview carried in the entry's label.
    pub preview: String,
}

/// The one-line preview of `command` a background command's label and its
/// start acknowledgement both carry.
fn command_preview(command: &str) -> String {
    crate::truncate(command.trim(), 60).replace(['\n', '\r'], " ")
}

/// The label a background command entry carries: `<command type>: <preview>`.
/// Shared by [`start_background_command`] and [`Tool::background_label`], so a
/// call moved to the background is labelled exactly like one started detached.
fn command_label(command_type: crate::ShellCommandType, preview: &str) -> String {
    format!("{}: {preview}", command_type.label_prefix())
}

/// Start `spec` detached: register its [`crate::BackgroundKind::Command`] entry,
/// pump the run's live output into that entry's ring-buffered log, and spawn the
/// supervisor that records its result on completion. Returns as soon as the
/// entry exists — neither caller waits for the command.
///
/// Push before spawning: `agent_cancel {id}` and the panel have to see the entry
/// as soon as this returns.
pub fn start_background_command(
    ctx: &ToolContext,
    spec: BackgroundCommand,
) -> StartedBackgroundCommand {
    let BackgroundCommand {
        cmd,
        command,
        timeout,
        raised_from,
        keep_ansi,
        command_type,
        tool_id,
    } = spec;
    let id = ctx.ids.next();
    let cancel = std::sync::Arc::new(tokio::sync::Notify::new());
    let preview = command_preview(&command);
    let label = command_label(command_type, &preview);
    {
        let mut v = ctx
            .background_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        v.push(crate::BackgroundTask {
            id,
            kind: crate::BackgroundKind::Command,
            command_type,
            tool_id,
            label,
            log: String::new(),
            done: false,
            result: None,
            delivered: false,
            cancelled: false,
            finished_at: None,
            cancel_notify: Some(std::sync::Arc::clone(&cancel)),
            started_at: Some(std::time::Instant::now()),
        });
    }
    // Detached context: replace the caller's stream sink with a private bounded
    // channel that feeds `BackgroundTask.log`, so the caller's stream closes
    // immediately when this returns.
    let (log_tx, mut log_rx) = tokio::sync::mpsc::channel::<String>(128);
    let mut bg_ctx = ctx.clone();
    bg_ctx.stream = Some(log_tx);
    let log_tasks = std::sync::Arc::clone(&bg_ctx.background_tasks);
    tokio::spawn(async move {
        while let Some(chunk) = log_rx.recv().await {
            append_background_log(&log_tasks, id, &chunk);
        }
    });
    let job = BackgroundCommandJob {
        id,
        cmd,
        command,
        timeout,
        raised_from,
        keep_ansi,
        cancel,
        bg_ctx,
    };
    tokio::spawn(async move {
        run_background_command(job).await;
    });
    StartedBackgroundCommand { id, preview }
}

struct BackgroundCommandJob {
    id: u64,
    cmd: tokio::process::Command,
    command: String,
    timeout: Duration,
    raised_from: Option<u64>,
    keep_ansi: bool,
    cancel: std::sync::Arc<tokio::sync::Notify>,
    bg_ctx: ToolContext,
}

/// Drive a detached `shell` command (`background: true`) until it finishes or
/// is cancelled via `cancel`.
async fn run_background_command(job: BackgroundCommandJob) {
    let BackgroundCommandJob {
        id,
        cmd,
        command,
        timeout,
        raised_from,
        keep_ansi,
        cancel,
        mut bg_ctx,
    } = job;
    // Register for cancellation BEFORE checking `cancelled` in the registry so
    // an `agent_cancel` that landed right after `v.push(...)` cannot be missed.
    let notified = cancel.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    {
        let v = bg_ctx
            .background_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let active = v.iter().any(|t| t.id == id && !t.cancelled);
        if !active {
            return;
        }
    }

    // Cap the display budget before `run_streamed_command` runs so truncation
    // happens once: a second `truncate_middle` pass afterwards would cut out
    // the middle of the already-bounded body — exactly where `overflow_preview`
    // puts the spool pointer.
    bg_ctx.max_output = bg_ctx.max_output.min(COMMAND_REPORT_MAX_BYTES);

    let outcome = tokio::select! {
        biased;
        _ = &mut notified => None,
        run = run_streamed_command(cmd, &command, timeout, keep_ansi, &bg_ctx) => Some(run),
    };
    let Some(run) = outcome else {
        // Cancelled: dropping `run_streamed_command` already killed the process
        // tree via `ProcessGroup`'s `Drop` + `kill_on_drop`.
        return;
    };

    let mut result = match run {
        Ok(run) => {
            let mut text = if bg_ctx.sandbox.wrap_tool_results {
                crate::wrap_untrusted(&format!("$ {command}"), &run.output)
            } else {
                run.output
            };
            if let Some(note) =
                crate::sandbox::sandbox_denial_note(&bg_ctx.sandbox, &text, bg_ctx.unix_style_paths)
            {
                text.push_str(&note);
            }
            // Non-zero exits already carry `[exit status: N]` from
            // `run_streamed_command`; include `[exit status: 0]` for clean exits
            // so the wake report always states the exit status explicitly.
            if run.passed {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str("[exit status: 0]");
            }
            text
        }
        Err(e) => format!("{e:#}"),
    };
    if let Some(asked) = raised_from {
        let note = crate::timeout_floor_note(asked, timeout.as_secs());
        result.push('\n');
        result.push_str(&note);
    }

    let mut v = bg_ctx
        .background_tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(entry) = v.iter_mut().find(|t| t.id == id)
        && !entry.cancelled
    {
        entry.done = true;
        entry.result = Some(result);
        entry.finished_at = Some(std::time::SystemTime::now());
    }
}

/// How long a timed-out command's pipes are drained after its process tree is
/// killed. The kill closes them, so this only bounds a descendant that escaped
/// it and still holds them open.
const KILLED_OUTPUT_DRAIN: std::time::Duration = std::time::Duration::from_secs(2);

/// Read one line (through `\n`) from `reader` into `buf`, but never buffer more
/// than `cap` bytes of it: once `buf` holds `cap` bytes the rest of an
/// over-long line is consumed and discarded up to its newline. This is the
/// memory bound `read_until` lacks — `read_until` would grow `buf` without
/// limit on a newline-less multi-gigabyte run (`tr '\0' a </dev/zero`, a huge
/// minified blob) and OOM the process before the [`BASH_LINE_CAP`] display cap
/// ever ran.
///
/// Returns `buf.len()` after the read: `0` means EOF with nothing buffered
/// (caller stops); any non-zero value means a line (possibly capped, possibly
/// the final newline-less tail at EOF) is ready to ingest. The trailing `\n` is
/// included when present. `overflowing` carries the "already past cap for this
/// line" state across calls so the loop stays cancel-safe (each `fill_buf`
/// await is the only suspension point, and it consumes nothing until it
/// returns), exactly as the persistent `buf` did for `read_until`.
async fn read_line_capped<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    overflowing: &mut bool,
    cap: usize,
) -> std::io::Result<usize> {
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(buf.len()); // EOF: hand back whatever partial line remains
        }
        let take = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |index| index + 1);
        if !*overflowing {
            let remaining = cap.saturating_sub(buf.len());
            if take <= remaining {
                buf.extend_from_slice(&available[..take]);
            } else {
                buf.extend_from_slice(&available[..remaining]);
                *overflowing = true; // drop the rest of this over-long line
            }
        }
        let ended = available[take - 1] == b'\n';
        reader.consume(take);
        if ended {
            *overflowing = false;
            return Ok(buf.len());
        }
    }
}

/// Spawn a configured command, streaming its stdout/stderr line-by-line to the
/// UI sink while accumulating a length-bounded view of the output. Full output
/// is written incrementally to an overflow file so the model can read/grep it
/// even when the in-memory view is truncated. Used by the `shell` tool.
///
/// `command` is the raw command string — the same one `cmd` runs. It is needed
/// for the result notes (grep-tail exit 1, spool reuse), which are about the
/// *shape* of the command rather than its output.
pub(crate) async fn run_streamed_command(
    mut cmd: tokio::process::Command,
    command: &str,
    timeout: Duration,
    keep_ansi: bool,
    ctx: &ToolContext,
) -> Result<CommandRun> {
    // Looked up *before* the run, so this run's own spool (recorded at the end)
    // can't answer for itself: the note is about output the model already had.
    let prior_spool = ctx.spooled_output_for(command);
    if !keep_ansi {
        // Ask first, strip second. Most tools honour these, and output that was
        // never coloured costs nothing to clean — but `rustfmt --check` colours its
        // diff regardless, and `color.ui = always` in a user's config overrides the
        // not-a-terminal check, so the strip at ingest below is what actually
        // guarantees it. Not set under `keep_ansi`: a caller asking for escapes
        // wants the child to emit them.
        cmd.env("NO_COLOR", "1")
            .env("CLICOLOR", "0")
            .env("CARGO_TERM_COLOR", "never");
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    // A model-supplied command must never read the TUI's terminal: something
    // like `sudo` prompting for a password would block on the user's keystrokes
    // for the whole timeout. Nothing here feeds the child stdin, so null it.
    cmd.stdin(Stdio::null());
    // Cancelled future → child must not linger.
    cmd.kill_on_drop(true);
    let (mut child, mut group) = crate::proc::spawn_group(&mut cmd).context("spawning command")?;
    let stdout = child.stdout.take().context("capturing stdout")?;
    let stderr = child.stderr.take().context("capturing stderr")?;
    let mut out_reader = BufReader::new(stdout);
    let mut err_reader = BufReader::new(stderr);

    // In-memory budget: ~1/5 head + ~4/5 tail ring (both measured in bytes).
    // 5× max_output keeps enough context for head+tail display while staying
    // orders of magnitude below a typical huge file.
    let mem_budget = ctx.max_output.saturating_mul(5).max(ctx.max_output);
    let head_budget = mem_budget / 5;
    let tail_budget = mem_budget - head_budget;

    let mut head = String::new();
    // Tail ring: each entry is one line (with its newline). Evict from front
    // when tail_bytes would exceed the budget.
    let mut tail: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    let mut tail_bytes: usize = 0;
    let mut total_bytes: usize = 0;
    let mut total_lines: usize = 0;
    // stdout alone, tracked separately from the merged view: a pipeline ending
    // in `grep` that matched nothing produces *no stdout* while its upstream
    // stage may have written plenty to stderr (`cargo` does), so the merged
    // total can't tell the two apart. See `GREP_TAIL_NOTE`.
    let mut stdout_bytes: usize = 0;

    // Overflow file: created only once output actually exceeds the display
    // caps — most commands never touch it. Until that point every ingested
    // line lives verbatim in `head` (it only starts spilling into the `tail`
    // ring once `head` reaches `head_budget`, which is sized to exactly
    // `ctx.max_output` — the same threshold that trips the byte cap below), so
    // when we first cross a cap, `head` holds everything except possibly the
    // line that just tripped it: a line that fills `head` to exactly
    // `head_budget` is routed to the `tail` ring (it does not fit in `head`),
    // and its `total_bytes` addition is what makes `over_cap` fire. The seed
    // write below appends that one line explicitly. Every line after that
    // point is appended as it arrives, same as before.
    let overflow_dir = crate::tool_output_dir();
    let mut overflow_path: Option<std::path::PathBuf> = None;
    let mut overflow_file: Option<BufWriter<std::fs::File>> = None;
    // Lines dropped for naming a credential file. Counted rather than silently
    // swallowed: output that vanished with no explanation reads as a broken command,
    // and a model that cannot tell "filtered" from "no matches" re-runs the search.
    let mut secrets_dropped: usize = 0;
    // The shape the per-line path filter cannot see: `git diff` names `.env` ONCE, in
    // a header, and then prints its contents as `+SECRET=…` lines that name no file
    // at all. See `DiffRedactor`.
    let mut redactor = crate::tools::secret_diff::DiffRedactor::default();
    // The per-line verdicts of `SecretLineMemo` are memoized per path token, so a
    // match-heavy run canonicalizes each distinct path once instead of per line.
    let mut secret_lines = crate::SecretLineMemo::default();

    macro_rules! ingest_line {
        ($line:expr) => {{
            let owned: String = $line;
            let line: &str = &owned;
            // Drop a line that names a credential file before it reaches anything —
            // the UI, the in-memory head/tail, or the spool. `rg -n "token" .` and
            // `grep -R secret` are how a broad search spills `.env` into the model's
            // context, and therefore to the model provider, with nobody intending it.
            //
            // A courtesy against the accidental case, not a boundary: `shell` permits
            // `cat ~/.ssh/id_rsa` and guardrails do not stop it. See
            // `SecretLineMemo`, which used to filter the `grep` tool's own
            // output — one path, while this front door stood open.
            // A diff header both opens a section and ends the previous one, so it is
            // always emitted — the model should see THAT a credential file changed,
            // just not what is in it.
            use crate::tools::secret_diff::LineAction;
            let action = redactor.observe(line, &ctx.cwd);
            if secret_lines.is_secret_line(line, &ctx.cwd) || action == LineAction::Drop {
                // A block expression, not a `continue`: this macro expands inside an
                // async body where the enclosing loop is not always the one a
                // `continue` would target.
                secrets_dropped += 1;
            } else if action == LineAction::ReplaceWithMarker {
                let marker = crate::tools::secret_diff::REDACTED_DIFF_MARKER;
                ctx.emit(format!("{marker}\n"));
                head.push_str(marker);
                head.push('\n');
                secrets_dropped += 1;
            } else {
                total_lines += 1;
                total_bytes += line.len(); // the owned line already carries its newline

                // The routing decision, captured up front: the line that trips
                // the byte cap is exactly the one that does not fit in `head`,
                // and the seed write below needs to know whether to append it.
                let went_to_tail = head.len() >= head_budget;
                if head.len() < head_budget {
                    head.push_str(line);
                } else {
                    let entry = line.to_string();
                    tail_bytes += entry.len();
                    tail.push_back(entry);
                    // Evict oldest tail entries to stay within the tail budget.
                    while tail_bytes > tail_budget {
                        if let Some(front) = tail.pop_front() {
                            tail_bytes -= front.len();
                        } else {
                            break;
                        }
                    }
                }

                let over_cap = total_bytes > ctx.max_output || total_lines > ctx.max_output_lines;
                if overflow_file.is_none() {
                    if over_cap {
                        // First time over a cap: open the file and seed it with
                        // everything ingested so far (verbatim in `head`) in one
                        // write, rather than having written every line from the
                        // start regardless of whether it would ever be needed.
                        // The line that just tripped the cap is the one `head`
                        // lacks when it filled `head` to exactly `head_budget`
                        // (it went to the `tail` ring instead) — append it so
                        // the spool misses nothing.
                        let _ = std::fs::create_dir_all(&overflow_dir);
                        let stamp = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_nanos())
                            .unwrap_or(0);
                        static COUNTER: std::sync::atomic::AtomicU64 =
                            std::sync::atomic::AtomicU64::new(0);
                        let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let p = overflow_dir.join(format!("shell-{stamp}-{seq}.txt"));
                        if let Ok(f) = std::fs::OpenOptions::new()
                            .create(true)
                            .write(true)
                            .open(&p)
                        {
                            let mut f = BufWriter::new(f);
                            let _ = f.write_all(head.as_bytes());
                            if went_to_tail {
                                let _ = f.write_all(line.as_bytes());
                            }
                            overflow_path = Some(p);
                            overflow_file = Some(f);
                        }
                    }
                } else if let Some(f) = &mut overflow_file {
                    // Already over the cap and the file is open: keep it in sync
                    // through the buffered writer (it was already seeded with
                    // everything up to the line that tripped `over_cap` above).
                    let _ = f.write_all(line.as_bytes());
                }
                // Stream to the UI last, moving the owned line — the trailing
                // newline is already part of the buffer, so nothing is copied.
                ctx.emit(owned);
            }
        }};
    }

    // Per-stream line state lives outside the read loop, so a deadline that
    // cuts the loop short can still drain what the killed command wrote.
    let mut out_done = false;
    let mut err_done = false;
    let mut out_buf = Vec::<u8>::new();
    let mut err_buf = Vec::<u8>::new();
    let mut out_over = false;
    let mut err_over = false;
    // One per stream: a string sequence one stream leaves open must not swallow
    // the other's lines.
    let mut out_cleaner = crate::ansi::LineCleaner::default();
    let mut err_cleaner = crate::ansi::LineCleaner::default();

    // Ingest the line read into `$buf`: it is already capped at BASH_LINE_CAP;
    // strip any trailing newline / carriage-return. Stdout's bytes are counted
    // after cleaning: the caps, the spool note and the grep-tail check are all
    // about what the model sees.
    macro_rules! take_line {
        ($buf:ident, $cleaner:ident, $stdout:expr) => {{
            // `read_line_capped` hands back an over-long line cut at the cap
            // and without its newline.
            let cut_short = $buf.len() >= BASH_LINE_CAP && $buf.last() != Some(&b'\n');
            if $buf.last() == Some(&b'\n') {
                $buf.pop();
            }
            if $buf.last() == Some(&b'\r') {
                $buf.pop();
            }
            let capped_len = $buf.len().min(BASH_LINE_CAP);
            let raw = String::from_utf8_lossy(&$buf[..capped_len]);
            // `None`: the line was payload of an escape string spanning lines.
            let line = if keep_ansi {
                Some(raw.into_owned())
            } else {
                $cleaner.clean_line(&raw).map(std::borrow::Cow::into_owned)
            };
            if let Some(mut line) = line {
                line.push('\n');
                if $stdout {
                    stdout_bytes += line.len();
                }
                ingest_line!(line);
            }
            // A cut line may have lost the terminator of an escape string it
            // opened (a long OSC 8 link, an inline image): carrying the string
            // on would hide the real lines after it. The note for lines an
            // abandoned string hid is hrdr's text, so `stdout_bytes` skips it.
            let note = if cut_short {
                $cleaner.close()
            } else {
                $cleaner.take_note()
            };
            if let Some(note) = note {
                ingest_line!(note + "\n");
            }
            $buf.clear();
        }};
    }

    // At the end of both streams, report what an escape string never
    // terminated took with it.
    macro_rules! close_cleaners {
        () => {{
            for note in [out_cleaner.close(), err_cleaner.close()]
                .into_iter()
                .flatten()
            {
                ingest_line!(note + "\n");
            }
        }};
    }

    // Read stdout + stderr concurrently to EOF; read_line_capped bounds each
    // line at BASH_LINE_CAP as it reads, so a single newline-less run (minified
    // source, `tr '\0' a </dev/zero`) is cut instead of buffered whole and
    // OOMing. At EOF it hands back a newline-less tail as a line of its own.
    macro_rules! read_to_eof {
        () => {
            loop {
                tokio::select! {
                    n = read_line_capped(&mut out_reader, &mut out_buf, &mut out_over, BASH_LINE_CAP), if !out_done => {
                        match n? {
                            0 => out_done = true,
                            _ => {
                                take_line!(out_buf, out_cleaner, true);
                                out_over = false;
                            }
                        }
                    }
                    n = read_line_capped(&mut err_reader, &mut err_buf, &mut err_over, BASH_LINE_CAP), if !err_done => {
                        match n? {
                            0 => err_done = true,
                            _ => {
                                take_line!(err_buf, err_cleaner, false);
                                err_over = false;
                            }
                        }
                    }
                    else => break,
                }
            }
        };
    }

    let collect = async {
        read_to_eof!();
        close_cleaners!();
        let status = child.wait().await.context("waiting on command")?;
        anyhow::Ok(status)
    };

    let timed = tokio::time::timeout(timeout, collect).await;
    let status = match timed {
        Ok(inner) => Some(inner?),
        Err(_) => {
            // Kill the whole process tree, not just `child`: `bash -c "npm
            // run dev"` forks `node`, and the `child.kill()` below alone only
            // reaps `bash` — `node` would keep holding its port forever.
            group.kill();
            let _ = child.kill().await;
            // What the command wrote before it died is still in the pipes, and a
            // line it had not finished is in its buffer: both are the partial
            // output the model needs to avoid re-running the command. The dead
            // tree closes the pipes, so this reaches EOF at once — unless a
            // descendant escaped the kill holding them, hence the bound.
            let drain = async {
                read_to_eof!();
                anyhow::Ok(())
            };
            match tokio::time::timeout(KILLED_OUTPUT_DRAIN, drain).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    ingest_line!(format!(
                        "[output after the kill could not be read: {error}]\n"
                    ));
                }
                Err(_) => {
                    if !out_buf.is_empty() {
                        take_line!(out_buf, out_cleaner, true);
                    }
                    if !err_buf.is_empty() {
                        take_line!(err_buf, err_cleaner, false);
                    }
                }
            }
            close_cleaners!();
            let mut msg = format!(
                "[command timed out after {}s; process killed — raise timeout_secs or \
                 run a narrower command]",
                timeout.as_secs()
            );
            msg.push('\n');
            ingest_line!(msg);
            None
        }
    };
    // A successful exit owns its descendants: the command may have backgrounded
    // a child on purpose (stdio redirected away from our pipes — a `dev/null`
    // daemon), and the guard's drop-kill must not SIGKILL it milliseconds after
    // the leader exits. Release on success only; the guard stays armed on
    // timeout/cancel/error, where the whole tree must still die.
    if status.is_some_and(|s| s.success()) {
        group.release();
    }
    // `None` only ever means the deadline fired — every other path waits for an
    // exit status. Kept as its own flag because it decides `Ok` vs `Err` below,
    // and `status` is consumed by the exit-code notes in between.
    let timed_out = status.is_none();
    let exit_code = status.as_ref().and_then(|s| s.code());
    if let Some(s) = status
        && !s.success()
    {
        // The NUMBER, not the platform's `Display`. Unix renders `ExitStatus` as
        // "exit status: 3" and Windows as "exit code: 3", so interpolating it gave
        // the model "[exit status: exit code: 3]" on Windows — noise in a line it
        // reads on every failure. A signal has no code, so it says so instead.
        let mut msg = match s.code() {
            Some(code) => format!("[exit status: {code}]"),
            None => format!("[killed by signal: {s}]"),
        };
        msg.push('\n');
        ingest_line!(msg);
    }

    // Flush the overflow file (drop closes it).
    if let Some(mut f) = overflow_file.take() {
        let _ = f.flush();
    }

    // ---- result notes: appended to whichever body is returned below ----
    let mut notes = String::new();
    // A grep tail that matched nothing: exit 1 is grep's verdict, not the
    // upstream command's. Gated on empty *stdout* — if grep printed matches and
    // something else still failed, exit 1 means what it says.
    if status.and_then(|s| s.code()) == Some(1) && stdout_bytes == 0 && has_grep_tail(command) {
        notes.push('\n');
        notes.push_str(GREP_TAIL_NOTE);
    }
    // The same base command already spilled its full output once this session:
    // point at that file rather than paying for the run again.
    if let Some(prior) = &prior_spool {
        notes.push_str(&format!(
            "\nnote: this command's full output from an earlier run is saved at {} — \
             grep/read that file instead of re-running, if you only need a different filter",
            crate::display_path(prior, ctx.unix_style_paths)
        ));
    }
    // Record this run's own spool for the next re-run (newest wins per base).
    if let Some(path) = &overflow_path {
        ctx.note_spooled_command(command, path);
    }

    // Keep score of what this session has actually verified, and say so on the
    // way out of a commit.
    //
    // Here rather than in `execute` because `status` is here: `None` is the
    // timeout (a killed suite proved nothing) and a non-zero exit is a real
    // answer that is still not a pass. Asking the `ExitStatus` IS the question.
    // Recovering it instead by matching the `[exit status: …]` marker back out
    // of text this function just wrote holds only until a command's own output
    // contains that string, and needs one spelling kept in sync across two
    // places to hold at all.
    let passed = status.is_some_and(|s| s.success());
    {
        let mut ledger = ctx
            .verification
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ledger.record(command, passed);
        // A note, never a block: a WIP commit mid-refactor is legitimate, and a
        // harness that refuses one teaches the model to route around it. Gated
        // on the commit having actually happened — a `git commit` that exited
        // non-zero (nothing staged, a rejecting hook) must not be told
        // "committed, but…" about a commit that is not there.
        if passed
            && crate::verification::is_git_commit(command)
            && let Some(note) = ledger.commit_note()
        {
            notes.push('\n');
            notes.push_str(&note);
        }
    }

    // Say when the filter took something, so output that vanished is not read as a
    // broken command or as "no matches" — either of which gets the search re-run.
    if secrets_dropped > 0 {
        let plural = if secrets_dropped == 1 {
            "line"
        } else {
            "lines"
        };
        notes.push_str(&format!(
            "\n[hrdr] {secrets_dropped} output {plural} naming a credential file (`.env`, a \
             key, a `.pem`) were withheld, so secrets do not enter the transcript. The command \
             ran normally and this is not an error. If you need to know that such a file \
             exists, list it (`ls`) rather than printing its contents."
        ));
    }

    // Nothing produced.
    if total_lines == 0 {
        return finish(format!("(no output){notes}"), timed_out, passed, exit_code);
    }

    // Within both display caps: return the full in-memory view (no pointer needed).
    if total_bytes <= ctx.max_output && total_lines <= ctx.max_output_lines {
        // head holds all lines in this branch.
        let out = head.trim_end();
        return finish(format!("{out}{notes}"), timed_out, passed, exit_code);
    }

    // Over the display cap: emit head + overflow pointer + tail, via the shared
    // `overflow_preview` so `shell`, `grep`, and `git` produce one marker format.
    //
    // `head`/`tail` above are only bounded by the roomy 5x in-memory ring
    // (`mem_budget`) — that headroom exists so nothing is dropped before we know
    // whether the run will overflow, not so the *returned* text can be that big.
    // Without a final trim here, one call could hand back ~1x (head) + ~4x (tail)
    // = ~5x max_output, silently blowing the budget every other tool enforces.
    // Re-trim head and tail to their share of the real display budget (same ~1/5
    // head, ~4/5 tail split `truncate_saved`'s `Middle` side uses).
    let tail_str: String = tail.iter().map(|s| s.as_str()).collect();
    let disp_head_bytes = ctx.max_output / 5;
    let disp_tail_bytes = ctx.max_output.saturating_sub(disp_head_bytes);
    let disp_head_lines = (ctx.max_output_lines / 5).max(1);
    let disp_tail_lines = ctx.max_output_lines.saturating_sub(disp_head_lines);
    let head_disp = cap_display(head.trim_end(), disp_head_bytes, disp_head_lines, false);
    let tail_disp = cap_display(
        tail_str.trim_start(),
        disp_tail_bytes,
        disp_tail_lines,
        true,
    );

    let body = crate::overflow_preview(
        &head_disp,
        &tail_disp,
        overflow_path.as_deref(),
        total_lines,
        total_bytes,
        ctx.unix_style_paths,
    );
    finish(format!("{body}{notes}"), timed_out, passed, exit_code)
}

/// What a finished command produced.
///
/// `passed` is carried alongside the text rather than left to be read back out
/// of it, because the two answer different questions. The text is what the model
/// sees, and a non-zero exit is a legitimate `Ok` tool result — the command ran
/// and answered. Whether it *succeeded* is a separate fact, and callers need
/// it: reconstructing it by grepping for `[exit status:` in output the tool just
/// assembled holds only until a command's own output contains that string.
pub struct CommandRun {
    pub output: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
}

/// The tool result for a finished run: `Ok` normally, `Err` when the deadline
/// fired and the process tree was killed.
///
/// A non-zero exit stays `Ok` — the command ran and answered, and the answer is
/// the output. A timeout is not an answer: the work was destroyed part-way, so
/// what came back describes an incomplete run and nothing about whether the
/// command would have succeeded. Reporting that as success is how a killed test
/// suite becomes a green one — an observed failure, where a session set
/// `timeout_secs: 30` on a three-crate `cargo test`, read the `ok` and committed.
///
/// The partial output rides the error rather than being dropped: it is often the
/// whole diagnosis (which test hung, how far the build got), and an error that
/// discards it forces a re-run of the command that just cost the deadline.
fn finish(
    body: String,
    timed_out: bool,
    passed: bool,
    exit_code: Option<i32>,
) -> Result<CommandRun> {
    if timed_out {
        bail!("{body}");
    }
    Ok(CommandRun {
        output: body,
        passed,
        exit_code,
    })
}

/// Start a user-typed shell command detached, with no sandbox and no guardrails
/// — the user's own shell, not the model's. It registers the same
/// [`crate::BackgroundKind::Command`] entry a `shell` call with
/// `background: true` does, so it returns immediately, streams into the
/// background panel, and its output reaches the conversation as a normal
/// background delivery when it finishes.
///
/// "No guardrails" means the configured command rules in [`ToolContext`], which
/// the caller empties. It does **not** mean unfiltered: the secret-file line
/// filter and the diff redactor live in `run_streamed_command` itself and
/// apply here too, so a `!command` will not show the user a line naming `.env`
/// and `!git diff` comes back redacted. That is deliberate — this output is put
/// into the model's history as well as on the user's screen — but it is not
/// what "no guardrails" says on its own.
pub fn start_user_command(
    shell: Shell,
    command: &str,
    timeout: Duration,
    keep_ansi: bool,
    ctx: &ToolContext,
) -> StartedBackgroundCommand {
    start_background_command(
        ctx,
        BackgroundCommand {
            cmd: shell.command(command),
            command: command.to_string(),
            timeout,
            raised_from: None,
            keep_ansi,
            command_type: crate::ShellCommandType::Normal,
            tool_id: None,
        },
    )
}

/// Trim already-bounded display text down to `max_bytes` and `max_lines`,
/// keeping whole lines from the front (`from_tail = false`, for `head`) or the
/// back (`from_tail = true`, for `tail`) — the same head/tail line-collection
/// `truncate_saved`'s `Middle` side does. `head`/`tail` are already in-memory
/// strings rather than something worth round-tripping through
/// `save_overflow` again, so this just splits on `'\n'` and defers to
/// `lib.rs`'s shared `collect_lines`, which byte-caps a single line wider
/// than `max_bytes` rather than dropping it, so the preview is never empty
/// when there's anything to show.
fn cap_display(text: &str, max_bytes: usize, max_lines: usize, from_tail: bool) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    crate::collect_lines(&lines, max_lines, max_bytes, from_tail)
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
mod tests {
    use crate::test_env;

    /// The WSL launchers Windows installs as `bash.exe` are never Git Bash.
    #[cfg(windows)]
    #[test]
    fn wsl_launchers_are_not_git_bash() {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        for launcher in [
            format!(r"{root}\System32\bash.exe"),
            format!(r"{root}\SysWOW64\bash.exe"),
            r"C:\Users\someone\AppData\Local\Microsoft\WindowsApps\bash.exe".to_string(),
        ] {
            assert!(
                super::is_wsl_launcher(std::path::Path::new(&launcher)),
                "{launcher}"
            );
        }
        for git_bash in [
            r"C:\Program Files\Git\bin\bash.exe",
            r"C:\Users\someone\scoop\apps\git\current\bin\bash.exe",
        ] {
            assert!(
                !super::is_wsl_launcher(std::path::Path::new(git_bash)),
                "{git_bash}"
            );
        }
    }

    /// A command marker only the named shell prints: each line is a syntax error
    /// or prints nothing in the other dialects. The marker is assembled at run
    /// time, so a shell that rejects the command and echoes its text back in the
    /// error cannot print it.
    fn identify(shell: super::Shell) -> &'static str {
        match shell {
            super::Shell::Bash => "test -n \"$BASH_VERSION\" && echo \"is\"\"-bash\"",
            super::Shell::Posix => {
                "case \"$0\" in *bash|*bash.exe) ;; *sh|*sh.exe) echo \"is\"\"-posix\";; esac"
            }
            super::Shell::PowerShell => "if ($PSVersionTable) { 'is' + '-powershell' }",
        }
    }

    /// Every offered shell is selectable by name and actually runs the command;
    /// omitting `shell` runs the default; an unknown name is refused with the
    /// list of what is offered. The schema carries the choice only when there is
    /// one to make.
    #[tokio::test]
    async fn each_offered_shell_runs_when_named_and_the_first_is_the_default() {
        use crate::Tool;

        let available = super::Shell::available();
        if available.is_empty() {
            return;
        }
        assert!(super::ShellTool::with_shells(&[]).is_none());
        let single = super::ShellTool::new(available[0]);
        assert!(single.parameters()["properties"].get("shell").is_none());

        let tool = super::ShellTool::with_shells(available).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::ToolContext::new(dir.path());
        for &shell in available {
            let marker = match shell {
                super::Shell::Bash => "is-bash",
                super::Shell::Posix => "is-posix",
                super::Shell::PowerShell => "is-powershell",
            };
            let out = tool
                .execute(
                    serde_json::json!({"command": identify(shell), "shell": shell.name()}),
                    &ctx,
                )
                .await
                .unwrap();
            assert!(out.contains(marker), "{}: {out}", shell.name());
        }
        let default = tool
            .execute(serde_json::json!({"command": identify(available[0])}), &ctx)
            .await
            .unwrap();
        assert_eq!(tool.shell(), Some(available[0]));
        assert!(default.contains("is-"), "{default}");

        let error = tool
            .execute(
                serde_json::json!({"command": "echo", "shell": "fish"}),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("not available"), "{error}");
        assert!(error.contains(available[0].name()), "{error}");

        if available.len() > 1 {
            let schema = tool.parameters();
            assert_eq!(
                schema["properties"]["shell"]["default"],
                available[0].name()
            );
            assert_eq!(
                schema["properties"]["shell"]["enum"]
                    .as_array()
                    .unwrap()
                    .len(),
                available.len()
            );
            // A shell this machine has, but the tool was not given, is refused.
            let missing = available[1];
            let error = single
                .execute(
                    serde_json::json!({"command": "echo", "shell": missing.name()}),
                    &ctx,
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("not available"), "{error}");
        }
    }

    /// The schema requires the display-only `description` and says what a good
    /// one is and gives an example.
    #[test]
    fn shell_schema_requires_a_description() {
        let schema = super::ShellTool::new(super::Shell::Bash).parameters();
        let prop = &schema["properties"]["description"];
        let text = prop["description"]
            .as_str()
            .expect("description is documented");
        assert!(text.contains("required"), "{text}");
        assert!(text.contains("what the command does"), "{text}");
        assert!(text.contains("Run the exit-code tests"), "{text}");
        let required = schema["required"].as_array().unwrap();
        assert!(
            required.iter().any(|name| name == "description"),
            "description must be required: {required:?}"
        );
    }

    /// `description` is display metadata only — serde treats it like any other
    /// unknown field, so even a non-string value is ignored and never fails the
    /// call or keeps the command from running. It does earn the required-note.
    #[tokio::test]
    async fn a_non_string_shell_description_is_ignored_and_the_command_runs() {
        let Some(shell) = super::Shell::detect() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let mut registry = crate::ToolRegistry::new();
        registry.register(std::sync::Arc::new(super::ShellTool::new(shell)));
        let ctx = crate::ToolContext::new(dir.path());
        for description in [serde_json::json!(42), serde_json::json!({"text": "Say"})] {
            let out = registry
                .execute(
                    "shell",
                    serde_json::json!({"command": "echo ran", "description": description}),
                    &ctx,
                )
                .await
                .expect("a non-string description is ignored, not a parse failure");
            assert!(out.contains("ran"), "{out}");
            assert!(out.ends_with(super::MISSING_DESCRIPTION_NOTE), "{out}");
        }
    }

    /// A call that leaves out `description` still runs, and its result ends
    /// with the note telling the model it is required.
    #[tokio::test]
    async fn a_shell_call_without_a_description_runs_and_is_told_it_is_required() {
        use crate::Tool;

        let Some(shell) = super::Shell::detect() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::ToolContext::new(dir.path());
        let out = super::ShellTool::new(shell)
            .execute(serde_json::json!({"command": "echo ran"}), &ctx)
            .await
            .expect("a call without a description still runs");
        assert!(out.contains("ran"), "{out}");
        assert!(
            out.ends_with(super::MISSING_DESCRIPTION_NOTE),
            "missing required-description note: {out}"
        );
    }

    /// A blank or control-only description is no description: it gets the note
    /// just like a missing one, and the command still runs.
    #[tokio::test]
    async fn blank_shell_descriptions_get_the_required_note() {
        let Some(shell) = super::Shell::detect() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let mut registry = crate::ToolRegistry::new();
        registry.register(std::sync::Arc::new(super::ShellTool::new(shell)));
        let ctx = crate::ToolContext::new(dir.path());
        for description in [
            serde_json::json!(""),
            serde_json::json!("   \t\n  "),
            serde_json::json!("\u{202e}\u{200b}"),
            serde_json::json!(null),
        ] {
            let out = registry
                .execute(
                    "shell",
                    serde_json::json!({"command": "echo ran", "description": description}),
                    &ctx,
                )
                .await
                .expect("a blank description still runs the command");
            assert!(out.contains("ran"), "{out}");
            assert!(
                out.ends_with(super::MISSING_DESCRIPTION_NOTE),
                "blank description should be told it is required: {out}"
            );
        }
    }

    /// A usable description satisfies the requirement — no note is appended.
    #[tokio::test]
    async fn a_described_shell_call_gets_no_required_note() {
        use crate::Tool;

        let Some(shell) = super::Shell::detect() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::ToolContext::new(dir.path());
        let out = super::ShellTool::new(shell)
            .execute(
                serde_json::json!({"command": "echo ran", "description": "Run the exit-code tests"}),
                &ctx,
            )
            .await
            .expect("a described call runs");
        assert!(out.contains("ran"), "{out}");
        assert!(
            !out.contains(super::MISSING_DESCRIPTION_NOTE),
            "a described call must not be nudged: {out}"
        );
    }

    /// The background start acknowledgement carries the same note when the
    /// call gave no usable description.
    #[tokio::test]
    async fn a_background_shell_call_without_a_description_is_told_it_is_required() {
        use crate::Tool;

        let Some(shell) = super::Shell::detect() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::ToolContext::new(dir.path());
        let tool = super::ShellTool::new(shell);
        let ack = tool
            .execute(
                serde_json::json!({"command": "echo bg-ran", "background": true}),
                &ctx,
            )
            .await
            .expect("a background call without a description still starts");
        assert!(ack.contains("started background command #"), "{ack}");
        assert!(
            ack.ends_with(super::MISSING_DESCRIPTION_NOTE),
            "background start ack missing note: {ack}"
        );

        let ack = tool
            .execute(
                serde_json::json!({
                    "command": "echo bg-desc",
                    "description": "Wait for the background echo",
                    "background": true,
                }),
                &ctx,
            )
            .await
            .expect("a described background call starts");
        assert!(
            !ack.contains(super::MISSING_DESCRIPTION_NOTE),
            "a described background call must not be nudged: {ack}"
        );
    }

    /// A user-typed `!command` starts the same detached
    /// [`crate::BackgroundKind::Command`] entry a `shell` call with
    /// `background: true` does — the `<type>: <preview>` label, no tool call
    /// behind it, a live log, and a result + finish time once it completes.
    #[tokio::test]
    async fn start_user_command_registers_a_detached_command() {
        let Some(shell) = super::Shell::detect() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = crate::ToolContext::new(dir.path());
        // What the TUI does for the user's own shell: no guardrails, and the
        // session agent's registry so the panel and `drain_background` see it.
        ctx.guardrails = std::sync::Arc::new(Vec::new());
        let started = super::start_user_command(
            shell,
            "echo user-bg",
            std::time::Duration::from_secs(30),
            true,
            &ctx,
        );
        assert_eq!(started.preview, "echo user-bg");

        let entry = {
            let tasks = ctx.background_tasks.lock().unwrap();
            tasks
                .iter()
                .find(|t| t.id == started.id)
                .cloned()
                .expect("the entry is registered before the call returns")
        };
        assert_eq!(entry.kind, crate::BackgroundKind::Command);
        assert_eq!(entry.label, "shell: echo user-bg");
        assert_eq!(entry.tool_id, None, "no tool call started it");
        assert!(entry.cancel_notify.is_some(), "a cancel can stop it");
        assert!(!entry.done, "it is registered as running");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let done = ctx
                .background_tasks
                .lock()
                .unwrap()
                .iter()
                .any(|t| t.id == started.id && t.done);
            if done {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the command never finished"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let entry = {
            let tasks = ctx.background_tasks.lock().unwrap();
            tasks
                .iter()
                .find(|t| t.id == started.id)
                .cloned()
                .expect("a finished command is retained")
        };
        assert!(!entry.cancelled);
        assert!(entry.finished_at.is_some(), "the completion is stamped");
        assert!(
            entry
                .result
                .as_deref()
                .is_some_and(|r| r.contains("user-bg")),
            "the result carries the output: {:?}",
            entry.result
        );
    }

    /// With Git installed, Windows sessions get Git Bash ahead of PowerShell.
    /// CI's Windows runners have Git; a machine without it falls through to
    /// PowerShell, which the assertion allows only when no Git Bash exists.
    #[cfg(windows)]
    #[test]
    fn windows_prefers_git_bash_when_it_exists() {
        match super::git_bash() {
            Some(bash) => {
                assert!(!super::is_wsl_launcher(&bash), "{}", bash.display());
                assert!(bash.is_file(), "{}", bash.display());
                assert_eq!(super::Shell::detect(), Some(super::Shell::Bash));
            }
            None => assert_ne!(super::Shell::detect(), Some(super::Shell::Bash)),
        }
    }

    /// The exit-status line carries a NUMBER, not the platform's rendering of
    /// `ExitStatus`.
    ///
    /// `format!("{status}")` reads "exit status: 3" on Unix and "exit code: 3" on
    /// Windows, so interpolating it gave the model `[exit status: exit code: 3]`
    /// there — and three tests pinned the Unix spelling, which is how it stayed
    /// unnoticed until the Windows runner ran them. The model reads this line on
    /// every failure; it should say the same thing everywhere.
    #[tokio::test]
    async fn the_exit_status_line_is_the_code_not_the_platform_wording() {
        let Some(shell) = test_env::shell() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let out = ShellTool::new(shell)
            .execute(serde_json::json!({"command": "exit 3"}), &ctx)
            .await
            .expect("a non-zero exit is still a result");
        assert!(out.contains("[exit status: 3]"), "{out}");
        // The shape the bug produced, on either platform's wording.
        assert!(!out.contains("exit code:"), "{out}");
        assert!(!out.contains("exit status: exit"), "{out}");
    }

    /// The overflow spool keeps the one line that crosses the byte cap.
    ///
    /// `max_output = 100` and 52 lines of `x` (104 bytes): lines 1-50 fill
    /// `head` to exactly 100 bytes, line 51 is the first one that does not fit
    /// (it goes to the `tail` ring) and its arrival is what trips `over_cap` —
    /// so when the spool file is seeded with `head`, that line is not in it.
    /// The seed must append it, or a grep of the spool cannot find it while the
    /// hint says "52 lines, 104 bytes".
    #[tokio::test]
    async fn the_overflow_spool_keeps_the_line_that_crosses_the_byte_cap() {
        let Some(shell) = test_env::shell() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ToolContext::new(dir.path());
        ctx.max_output = 100;
        ctx.max_output_lines = 10_000;
        // 52 lines of "x" = 104 bytes: line 51 is the one that crosses the cap,
        // and it is exactly the line the spool used to drop.
        let command = match shell {
            Shell::Bash => "printf 'x\\n%.0s' {1..52}".to_string(),
            Shell::Posix => {
                "i=0; while [ $i -lt 52 ]; do printf 'x\\n'; i=$((i+1)); done".to_string()
            }
            Shell::PowerShell => "1..52 | ForEach-Object { 'x' }".to_string(),
        };
        let out = ShellTool::new(shell)
            .execute(
                serde_json::json!({"command": command.clone(), "description": "Check the spool keeps the line crossing the cap"}),
                &ctx,
            )
            .await
            .expect("a command that overflows is still a result");
        let spool = ctx
            .spooled_output_for(&command)
            .expect("the run spilled to a spool file");
        let contents = std::fs::read_to_string(&spool).expect("spool readable");
        assert_eq!(
            contents.lines().count(),
            52,
            "spool holds every line: {out}"
        );
        assert!(out.contains("52 lines"), "{out}");
    }

    /// **A shell that is present but cannot run anything is not a shell.**
    ///
    /// `detect` used to answer from `which` alone, which is wrong on Windows:
    /// `System32\bash.exe` is the WSL launcher and exists whether or not a distro
    /// does. Every command then failed with a UTF-16 error and a non-zero exit — and
    /// it shadows Git Bash on `PATH`, so the machine looked shell-less while a usable
    /// `sh.exe` sat beside the `bash.exe` that could not be used. Four `verify` tests
    /// were failing on the Windows runner for exactly this, and the product was
    /// broken the same way for any user with the stub and no distro.
    ///
    /// Asserted as the property, not the mechanism: whatever `detect` returns must
    /// run a trivial command. On a host with no usable shell it returns `None`, and
    /// there is nothing to check.
    #[test]
    fn a_detected_shell_can_actually_run_a_command() {
        let Some(shell) = test_env::shell() else {
            return;
        };
        assert!(
            shell.runs(),
            "{shell:?} was detected but cannot run `exit 0`"
        );
        let out = std::process::Command::new(shell.executable())
            .args(shell.invoke_args())
            .arg("echo probe")
            .output()
            .expect("the detected shell spawns");
        assert!(out.status.success(), "{out:?}");
        // UTF-8, not the UTF-16 the WSL stub emits — the shape that made the
        // Windows failure so hard to read.
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "probe");
        assert!(
            !out.stdout.contains(&0),
            "output must not be UTF-16: {:?}",
            out.stdout
        );
    }
    use super::*;

    /// Every dialect answers the whole seam, and the answers agree with each
    /// other: `command` invokes `program` with `invoke_args`, and `quote`
    /// produces something that shell would read as one literal argument. A new
    /// variant added to `Shell` fails this test until it fills all of them in
    /// — which is the point of keeping them on one type.
    #[test]
    fn every_shell_answers_the_whole_seam() {
        for shell in [Shell::Bash, Shell::Posix, Shell::PowerShell] {
            assert!(!shell.program().is_empty());
            assert!(!shell.invoke_args().is_empty());
            assert!(!shell.env_label().is_empty());
            assert!(!shell.tool_description().is_empty());

            let cmd = shell.command("echo hi");
            let std_cmd = cmd.as_std();
            assert_eq!(
                std_cmd.get_program(),
                shell.executable(),
                "{shell:?} spawns its own program"
            );
            let stem = std::path::Path::new(shell.executable())
                .file_stem()
                .map(|stem| stem.to_string_lossy().to_ascii_lowercase());
            let program_stem = shell
                .program()
                .trim_end_matches(".exe")
                .to_ascii_lowercase();
            assert_eq!(
                stem.as_deref(),
                Some(program_stem.as_str()),
                "{shell:?}'s executable is its program, wherever PATH found it: {:?}",
                shell.executable()
            );
            let args: Vec<_> = std_cmd
                .get_args()
                .map(|a| a.to_string_lossy().to_string())
                .collect();
            let mut expected: Vec<String> =
                shell.invoke_args().iter().map(|a| a.to_string()).collect();
            let through_env = cfg!(windows) && shell != Shell::PowerShell;
            let expected_command = match shell {
                Shell::PowerShell => format!("{}; echo hi", Shell::powershell_prelude()),
                Shell::Bash | Shell::Posix if through_env => MSYS_COMMAND_ARG.to_string(),
                Shell::Bash | Shell::Posix => "echo hi".to_string(),
            };
            expected.push(expected_command);
            assert_eq!(args, expected, "{shell:?} passes the command last");
            let env: Vec<_> = std_cmd.get_envs().collect();
            let expected_env: Vec<_> = if through_env {
                vec![
                    (
                        std::ffi::OsStr::new(SHELL_COMMAND_VAR),
                        Some(std::ffi::OsStr::new("echo hi")),
                    ),
                    (
                        std::ffi::OsStr::new(SHELL_SCRIPT_VAR),
                        Some(std::ffi::OsStr::new(MSYS_COMMAND_SCRIPT)),
                    ),
                ]
            } else {
                Vec::new()
            };
            assert_eq!(
                env, expected_env,
                "{shell:?} carries the command in the environment only on Windows bash and sh"
            );

            // Quoting is a wrapper, not a passthrough: the raw string can't
            // survive unquoted or it would be re-parsed by the shell.
            let quoted = shell.quote("a b");
            assert_ne!(quoted, "a b", "{shell:?} must quote");
            assert!(quoted.contains("a b"), "{shell:?} keeps the content");
        }
    }

    /// The POSIX caveat tracks the dialect, not a program-name string — the
    /// prompt gate reads this rather than comparing against `"sh"`.
    #[test]
    fn only_posix_sh_asks_for_the_bashism_caveat() {
        assert!(Shell::Posix.needs_posix_caveat());
        assert!(!Shell::Bash.needs_posix_caveat());
        assert!(!Shell::PowerShell.needs_posix_caveat());
    }

    /// A newline-less run far larger than the cap is bounded *as it is read* —
    /// `buf` never grows past `cap` — and the over-long line is drained through
    /// its newline so the next line comes back intact. This is the memory bound
    /// `read_until` lacked: it would have buffered the whole 1 MiB run first.
    #[tokio::test]
    async fn read_line_capped_bounds_a_newlineless_run_and_resumes() {
        // 1 MiB of 'a' with no newline, then a newline, then a short line.
        let mut data = vec![b'a'; 1 << 20];
        data.push(b'\n');
        data.extend_from_slice(b"second\n");
        let mut reader = BufReader::new(&data[..]);

        let mut buf = Vec::new();
        let mut over = false;
        let n = read_line_capped(&mut reader, &mut buf, &mut over, 64)
            .await
            .unwrap();
        assert_eq!(n, 64, "the over-long line is handed back capped");
        assert!(
            buf.len() <= 64,
            "buffer never exceeds the cap: {}",
            buf.len()
        );

        // The rest of that line was discarded up to its newline, so the next
        // read yields the following line whole (not a tail of the 1 MiB run).
        buf.clear();
        over = false;
        let n = read_line_capped(&mut reader, &mut buf, &mut over, 64)
            .await
            .unwrap();
        assert_eq!(&buf[..n], b"second\n");

        // EOF returns 0 with nothing buffered.
        buf.clear();
        over = false;
        assert_eq!(
            read_line_capped(&mut reader, &mut buf, &mut over, 64)
                .await
                .unwrap(),
            0
        );
    }

    /// A shell command gets five minutes unless the model says otherwise — and the
    /// schema *says so*, for both shell backends.
    ///
    /// The default has to cover the commands actually worth running: a cold
    /// `cargo build`, a full test suite, an `npm install` on a fresh tree. At two
    /// minutes those died just often enough to matter, and a killed build teaches
    /// the model nothing — it retries something narrower, and the work is redone
    /// rather than finished. A genuine hang is still caught; it just gets a
    /// realistic amount of rope first.
    ///
    /// `timeout_secs` is only useful if the model can *see* what it overrides: a
    /// default it doesn't know about is a default it won't reason about. So the
    /// number, its unit, and when to raise it all live in the description the model
    /// is handed with every request.
    #[test]
    fn a_shell_command_gets_five_minutes_by_default_and_says_so() {
        assert_eq!(
            DEFAULT_TOOL_TIMEOUT_SECS, 300,
            "five minutes: long enough for a cold build, short enough to catch a hang"
        );

        // Both backends, through the schema each actually advertises.
        let schemas = [
            ShellTool::new(Shell::Bash).parameters(),
            ShellTool::new(Shell::Posix).parameters(),
            ShellTool::new(Shell::PowerShell).parameters(),
        ];
        for schema in schemas {
            assert!(
                schema["properties"]["timeout_ms"].is_null(),
                "the millisecond spelling must not reappear in the schema"
            );
            let desc = schema["properties"]["timeout_secs"]["description"]
                .as_str()
                .expect("timeout_secs is documented");
            assert!(
                desc.contains("seconds"),
                "the unit is the whole point of the rename: {desc}"
            );
            assert!(
                desc.contains("300"),
                "the model must see the default it is overriding: {desc}"
            );
            assert!(
                desc.contains("5 minutes"),
                "and in units a reader parses at a glance: {desc}"
            );
            assert!(
                desc.contains("cold build"),
                "and when raising it beats being killed: {desc}"
            );
        }
    }

    /// An unset `timeout_secs` means the default, not "no timeout" — and a set one is
    /// honoured. The parse is the only thing standing between a hung command and a
    /// wedged turn.
    #[test]
    fn timeout_secs_defaults_when_absent_and_is_honoured_when_given() {
        let default: ShellArgs = serde_json::from_value(serde_json::json!({"command": "true"}))
            .expect("command alone is valid");
        assert_eq!(default.timeout_secs, None, "absent means absent");
        assert_eq!(
            Duration::from_secs(default.timeout_secs.unwrap_or(DEFAULT_TOOL_TIMEOUT_SECS)),
            Duration::from_secs(300),
            "…and absent resolves to five minutes"
        );

        let given: ShellArgs =
            serde_json::from_value(serde_json::json!({"command": "true", "timeout_secs": 900}))
                .expect("an override is valid");
        assert_eq!(
            Duration::from_secs(given.timeout_secs.unwrap_or(DEFAULT_TOOL_TIMEOUT_SECS)),
            Duration::from_secs(900),
            "a model that asks for fifteen minutes gets fifteen minutes"
        );
    }

    /// With one shell installed the schema has no `shell` key, but a call
    /// naming one still reaches `select` and its "not available" refusal.
    #[tokio::test]
    async fn a_shell_named_with_one_installed_gets_the_tools_own_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let tool = ShellTool::new(Shell::Posix);
        assert!(tool.parameters()["properties"]["shell"].is_null());
        let mut registry = crate::ToolRegistry::new();
        registry.register(std::sync::Arc::new(tool));
        let err = registry
            .execute(
                "shell",
                json!({"command": "echo ran", "shell": "no-such-shell"}),
                &ToolContext::new(dir.path()),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("is not available here"), "{err}");
    }

    /// The old spelling must fail loudly, not quietly.
    ///
    /// `ShellArgs` has no `deny_unknown_fields` (no arg struct in the crate
    /// does), so serde would drop a stray `timeout_ms` on the floor and run the
    /// command on the five-minute default — the model asked for thirty seconds
    /// and got five minutes, with nothing said. The guard turns that into an
    /// error the model can act on, and does the ms→s division in the message so
    /// the retry is obvious.
    #[tokio::test]
    async fn the_old_millisecond_spelling_is_rejected_with_the_converted_value() {
        // Serde really does ignore it — this is what the guard exists to catch.
        let slipped: ShellArgs =
            serde_json::from_value(serde_json::json!({"command": "true", "timeout_ms": 30_000}))
                .expect("serde ignores unknown fields");
        assert_eq!(
            slipped.timeout_secs, None,
            "silently the default — the hazard"
        );

        let ctx = ToolContext::new(std::path::PathBuf::from("."));
        let err = ShellTool::new(Shell::Bash)
            .execute(json!({"command": "true", "timeout_ms": 30_000}), &ctx)
            .await
            .expect_err("the ms spelling is poison")
            .to_string();
        assert!(err.contains("`timeout_ms` is gone"), "{err}");
        assert!(err.contains("timeout_secs"), "{err}");
        assert!(
            err.contains("30 seconds"),
            "the message does the division: {err}"
        );

        // A non-numeric value still names the field; it just can't convert.
        let err = ShellTool::new(Shell::Bash)
            .execute(json!({"command": "true", "timeout_ms": "soon"}), &ctx)
            .await
            .expect_err("still poison")
            .to_string();
        assert!(err.contains("`timeout_ms` is gone"), "{err}");
        assert!(!err.contains("looks like"), "no bogus conversion: {err}");
    }

    /// **End to end.** A command that colours its output reaches the model as
    /// text, and reaches it with the escapes only when they were asked for.
    ///
    /// `printf` is used rather than a real formatter so this asserts the tool's
    /// behaviour and not some other program's colour policy.
    #[tokio::test]
    async fn colour_is_stripped_from_output_unless_it_was_asked_for() {
        let Some(shell) = test_env::shell() else {
            return;
        };
        let ctx = ToolContext::new(std::path::PathBuf::from("."));
        let cmd = match shell {
            Shell::Bash | Shell::Posix => {
                r#"printf '\033[31m-        removed\033[m\n\033[32m+        added\033[m\n'"#
            }
            Shell::PowerShell => {
                r#"Write-Output "$([char]27)[31m-        removed$([char]27)[m"; Write-Output "$([char]27)[32m+        added$([char]27)[m""#
            }
        };

        let clean = ShellTool::new(shell)
            .execute(json!({"command": cmd}), &ctx)
            .await
            .expect("the command runs");
        assert!(
            clean.contains("-        removed") && clean.contains("+        added"),
            "the text survives: {clean:?}"
        );
        assert!(
            !clean.contains('\x1b'),
            "no escape reaches the model by default: {clean:?}"
        );

        let raw = ShellTool::new(shell)
            .execute(json!({"command": cmd, "keep_ansi": true}), &ctx)
            .await
            .expect("the command runs");
        assert!(
            raw.contains("\x1b[31m"),
            "the escape hatch hands back what the program actually wrote: {raw:?}"
        );
    }

    /// **End to end.** An OSC whose payload spans lines is dropped whole: the
    /// cleaner carries "inside a string sequence" from one line to the next, so
    /// the continuation line no longer prints as text, and what follows the
    /// terminator still does.
    #[tokio::test]
    async fn a_string_sequence_spanning_lines_is_dropped_whole() {
        let Some(shell) = test_env::shell() else {
            return;
        };
        let ctx = ToolContext::new(std::path::PathBuf::from("."));
        let cmd = match shell {
            Shell::Bash | Shell::Posix => {
                r#"printf 'before\033]0;first\nsecret payload\nlast\033\\after\n'"#
            }
            Shell::PowerShell => {
                r#"Write-Output "before$([char]27)]0;first"; Write-Output "secret payload"; Write-Output "last$([char]27)\after""#
            }
        };

        let out = ShellTool::new(shell)
            .execute(json!({"command": cmd}), &ctx)
            .await
            .expect("the command runs");
        assert!(
            out.contains("before") && out.contains("after"),
            "the text around the sequence survives: {out:?}"
        );
        assert!(
            !out.contains("secret payload") && !out.contains("last") && !out.contains("first"),
            "no line of the payload leaks: {out:?}"
        );
    }

    /// **End to end.** The command reaches the shell byte for byte. On Windows
    /// this is Git Bash, whose MSYS runtime parses its own command line: `\\`
    /// and `\"` came through `Command::arg` as `\` and `"`, so a printf format
    /// or a regex silently changed meaning. Elsewhere it guards the same
    /// contract for free.
    #[tokio::test]
    async fn the_shell_receives_the_command_byte_for_byte() {
        let Some(shell) = test_env::shell() else {
            return;
        };
        if shell == Shell::PowerShell {
            return;
        }
        let ctx = ToolContext::new(std::path::PathBuf::from("."));
        let cmd = concat!(
            r#"printf '%s\n' 'a\\b' "q\"q" '*' 'x\y' 'end\' 'end\\' "#,
            r#"'{a,b}' '~' 'C:\\dir\\' "it's" '  two  spaces' 'one"#,
            "\n",
            r#"two'"#,
        );
        let out = ShellTool::new(shell)
            .execute(
                json!({"command": cmd, "description": "Check the command reaches the shell"}),
                &ctx,
            )
            .await
            .expect("the command runs");
        let expected = concat!(
            r#"a\\b"#,
            "\n",
            r#"q"q"#,
            "\n*\n",
            r"x\y",
            "\n",
            r"end\",
            "\n",
            r"end\\",
            "\n{a,b}\n~\n",
            r"C:\\dir\\",
            "\nit's\n  two  spaces\none\ntwo",
        );
        assert_eq!(out.trim_end(), expected);
    }

    /// What goes on Git Bash's command line holds nothing either MSYS mode
    /// reads as syntax: no quote, backslash or glob character, and braces only
    /// with whitespace beside them, so `Command::arg` quotes the argument and
    /// `globify` treats them literally. The script it expands survives the
    /// unquoted expansion: no glob character, and single spaces only, which
    /// `eval` puts back. Both name the variables the command travels in.
    #[test]
    fn the_msys_command_line_holds_nothing_msys_parses() {
        assert!(
            !MSYS_COMMAND_ARG.contains(['"', '\'', '\\', '*', '?', '[']),
            "{MSYS_COMMAND_ARG}"
        );
        assert!(
            !MSYS_COMMAND_ARG.contains(['{', '}']) || MSYS_COMMAND_ARG.contains([' ', '\t']),
            "braces outside `Command::arg`'s quotes: {MSYS_COMMAND_ARG}"
        );
        assert_eq!(
            MSYS_COMMAND_ARG,
            format!("eval ${{{SHELL_SCRIPT_VAR}:-exit 125}}")
        );
        assert!(
            !MSYS_COMMAND_SCRIPT.contains(['*', '?', '[', '\t', '\n', '\\'])
                && !MSYS_COMMAND_SCRIPT.contains("  ")
                && MSYS_COMMAND_SCRIPT.trim() == MSYS_COMMAND_SCRIPT,
            "{MSYS_COMMAND_SCRIPT}"
        );
        assert!(MSYS_COMMAND_SCRIPT.contains(&format!("=${SHELL_COMMAND_VAR};")));
        assert!(
            MSYS_COMMAND_SCRIPT.contains(&format!("unset {SHELL_COMMAND_VAR} {SHELL_SCRIPT_VAR};"))
        );
    }

    /// The Windows form with its script variable lost on the way — a wrapper
    /// that cleared the environment, say — fails with a status of its own,
    /// where a bare `eval $HRDR_SHELL_SCRIPT` ran nothing and reported success.
    #[test]
    fn a_missing_script_variable_fails_loudly() {
        let Some(shell) = test_env::shell() else {
            return;
        };
        if shell == Shell::PowerShell {
            return;
        }
        let invocation = shell.invocation_with("echo ran", true);
        let out = std::process::Command::new(shell.executable())
            .args(&invocation.args)
            .env_remove(SHELL_SCRIPT_VAR)
            .env(SHELL_COMMAND_VAR, "echo ran")
            .stdin(std::process::Stdio::null())
            .output()
            .expect("the shell runs");
        assert_eq!(out.status.code(), Some(125), "{out:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
    }

    /// The Windows form, run by this machine's own bash or sh: the command
    /// arrives exactly, sees no positional parameters, and no child inherits the
    /// variables it travelled in. Every platform runs it, so a broken script is
    /// caught here rather than only on a Windows runner.
    #[test]
    fn the_environment_invocation_runs_the_command_exactly_and_hides_it_from_children() {
        let Some(shell) = test_env::shell() else {
            return;
        };
        if shell == Shell::PowerShell {
            return;
        }
        let command = concat!(
            r#"printf '%s\n' 'a\\b' "q\"q" 'x\y' '* [a]?' "$#" "$0"; "#,
            r#"env | grep -c HRDR_SHELL_"#,
        );
        let invocation = shell.invocation_with(command, true);
        assert!(!invocation.env.is_empty(), "travels in the environment");
        let out = std::process::Command::new(shell.executable())
            .args(&invocation.args)
            .envs(invocation.env.clone())
            .stdin(std::process::Stdio::null())
            .output()
            .expect("the shell runs");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(
            lines[..5],
            [r"a\\b", r#"q"q"#, r"x\y", "* [a]?", "0"],
            "{stdout:?}"
        );
        assert_eq!(
            lines[6..],
            ["0"],
            "no child sees either variable: {stdout:?}"
        );
    }

    /// **End to end.** A command longer than the MSYS runtime's `MAXPATHLEN`
    /// (`PATH_MAX`, 4096) comes back whole. Read from msys2-runtime's source,
    /// not observed: on the command line `globify` would copy it through
    /// `glob`'s pattern buffer of that size. Only a Windows run guards anything
    /// here; elsewhere the command never meets MSYS.
    #[tokio::test]
    async fn a_command_longer_than_an_msys_path_arrives_whole() {
        const LONG_COMMAND_CHARS: usize = 6_000;
        let Some(shell) = test_env::shell() else {
            return;
        };
        if shell == Shell::PowerShell {
            return;
        }
        let ctx = ToolContext::new(std::path::PathBuf::from("."));
        let body = "x".repeat(LONG_COMMAND_CHARS);
        let cmd = format!("v='{body}'; echo \"${{#v}}\"; echo end");
        let out = ShellTool::new(shell)
            .execute(
                json!({"command": cmd, "description": "Check a long command arrives whole"}),
                &ctx,
            )
            .await
            .expect("the command runs");
        assert_eq!(out.trim_end(), format!("{LONG_COMMAND_CHARS}\nend"));
    }

    /// **End to end.** Whatever carried the command to the shell is gone
    /// before the command runs, so nothing it starts inherits a copy. Only a
    /// Windows run guards anything here: elsewhere the command travels on the
    /// command line and no such variable is ever set.
    #[tokio::test]
    async fn the_command_variable_is_not_inherited() {
        let Some(shell) = test_env::shell() else {
            return;
        };
        if shell == Shell::PowerShell {
            return;
        }
        let ctx = ToolContext::new(std::path::PathBuf::from("."));
        let out = ShellTool::new(shell)
            .execute(
                json!({"command": "env | grep -c HRDR_SHELL_; true", "description": "Check the variable is not inherited"}),
                &ctx,
            )
            .await
            .expect("the command runs");
        assert_eq!(out.trim_end(), "0");
    }

    /// **End to end.** A one-line OSC longer than `BASH_LINE_CAP` loses its
    /// terminator to the line cap; the open sequence must end with that line,
    /// not swallow the real output after it.
    #[tokio::test]
    async fn an_escape_string_cut_by_the_line_cap_does_not_hide_the_next_line() {
        let Some(shell) = test_env::shell() else {
            return;
        };
        let ctx = ToolContext::new(std::path::PathBuf::from("."));
        let payload = BASH_LINE_CAP + 1_000;
        let cmd = match shell {
            Shell::Bash | Shell::Posix => {
                format!(r#"printf '\033]52;c;%0{payload}d\007\nafter\n' 0"#)
            }
            Shell::PowerShell => format!(
                r#"Write-Output ("$([char]27)]52;c;" + ('0' * {payload}) + "$([char]7)"); Write-Output "after""#
            ),
        };

        let out = ShellTool::new(shell)
            .execute(json!({"command": cmd}), &ctx)
            .await
            .expect("the command runs");
        assert!(out.contains("after"), "the next line survives: {out:?}");
        assert!(!out.contains("0000"), "the payload does not leak: {out:?}");
        assert!(
            !out.contains("dropped"),
            "nothing but the sequence's own line was hidden: {out:?}"
        );
    }

    /// **End to end.** A string the program never terminates hides the lines
    /// after it only until the stream ends, and the output says how many.
    #[tokio::test]
    async fn an_unterminated_escape_string_reports_the_lines_it_hid() {
        let Some(shell) = test_env::shell() else {
            return;
        };
        let ctx = ToolContext::new(std::path::PathBuf::from("."));
        let cmd = match shell {
            Shell::Bash | Shell::Posix => r#"printf 'shown\033Pq\nlost one\nlost two\n'"#,
            Shell::PowerShell => {
                r#"Write-Output "shown$([char]27)Pq"; Write-Output "lost one"; Write-Output "lost two""#
            }
        };

        let out = ShellTool::new(shell)
            .execute(json!({"command": cmd}), &ctx)
            .await
            .expect("the command runs");
        assert!(out.contains("shown"), "{out:?}");
        assert!(!out.contains("lost"), "{out:?}");
        assert!(
            out.contains(&crate::ansi::dropped_note(2)),
            "the loss is on the record: {out:?}"
        );
    }

    /// The default also asks the child not to colour in the first place, which is
    /// what keeps the tokens from being spent at all — the strip is the backstop
    /// for tools that colour regardless. Under `keep_ansi` the child is left alone,
    /// or a caller testing its own colour output would find it disabled.
    ///
    /// Asserted against the *ambient* values, never against empty ones: what hrdr
    /// owns is whether it overrides these, not what the surrounding environment
    /// holds. CI sets `CARGO_TERM_COLOR=always` for its own logs, so a test
    /// demanding an unset variable passes on a clean laptop and fails there.
    #[tokio::test]
    async fn the_child_is_told_not_to_colour_unless_escapes_were_asked_for() {
        let Some(shell) = test_env::shell() else {
            return;
        };
        let ctx = ToolContext::new(std::path::PathBuf::from("."));
        let cmd = match shell {
            Shell::Bash | Shell::Posix => {
                "echo \"NO_COLOR=[$NO_COLOR] CARGO_TERM_COLOR=[$CARGO_TERM_COLOR]\""
            }
            Shell::PowerShell => {
                "Write-Output \"NO_COLOR=[$env:NO_COLOR] CARGO_TERM_COLOR=[$env:CARGO_TERM_COLOR]\""
            }
        };
        let ambient = |k: &str| std::env::var(k).unwrap_or_default();

        // Default: hrdr's values win, whatever the environment said.
        let out = ShellTool::new(shell)
            .execute(json!({"command": cmd}), &ctx)
            .await
            .unwrap();
        assert!(out.contains("NO_COLOR=[1]"), "{out}");
        assert!(out.contains("CARGO_TERM_COLOR=[never]"), "{out}");

        // `keep_ansi`: hrdr sets nothing, so the child sees exactly what this
        // process sees — which is the property, and it holds on any machine.
        let out = ShellTool::new(shell)
            .execute(json!({"command": cmd, "keep_ansi": true}), &ctx)
            .await
            .unwrap();
        assert!(
            out.contains(&format!("NO_COLOR=[{}]", ambient("NO_COLOR"))),
            "NO_COLOR passed through unchanged: {out}"
        );
        assert!(
            out.contains(&format!(
                "CARGO_TERM_COLOR=[{}]",
                ambient("CARGO_TERM_COLOR")
            )),
            "CARGO_TERM_COLOR passed through unchanged: {out}"
        );
    }

    /// The point of the whole `proc` module: a timeout must kill the entire
    /// process tree, not just the `bash` leader. `bash -c "npm run dev"`
    /// forking `node` is the motivating case — this stands a `sleep`
    /// (backgrounded, so it outlives `bash`'s own foreground sleep) in for
    /// `node` and checks it's actually dead, not just `bash`.
    ///
    /// Without the process-group kill, `child.kill()` alone reaps only
    /// `bash`; the backgrounded `sleep` — same process group, same session,
    /// no controlling terminal to notice `bash` is gone — keeps running for
    /// its full 5s, and the marker file would appear right on schedule.
    #[tokio::test]
    async fn timeout_kills_the_whole_process_tree_not_just_the_leader() {
        let Some(shell) = test_env::shell() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("grandchild-finished");

        // Background a grandchild that will touch `marker` unless it is killed
        // (standing in for a long-lived `node` server), then block in the
        // foreground on a sleep of our own so the leader is still alive when
        // the one-second timeout below fires.
        let command = match shell {
            Shell::Bash | Shell::Posix => format!(
                "{} sleep 30",
                test_env::backgrounded_grandchild(shell, &marker)
            ),
            Shell::PowerShell => format!(
                "{}; Start-Sleep -Seconds 30",
                test_env::backgrounded_grandchild(shell, &marker)
            ),
        };

        // A one-second deadline is the whole point of this test, so opt out of
        // the floor that would otherwise raise it to the default.
        let mut ctx = ToolContext::new(dir.path().to_path_buf());
        ctx.enforce_timeout_floor = false;
        let started = std::time::Instant::now();
        let err = ShellTool::new(shell)
            .execute(json!({"command": command, "timeout_secs": 1}), &ctx)
            .await
            .expect_err("a killed command is not a successful one");
        let out = err.to_string();
        assert!(out.contains("timed out"), "{out}");

        assert!(
            !test_env::grandchild_finished(&marker, started).await,
            "the grandchild survived the timeout — only the leader was killed, \
             not its process tree"
        );
    }

    /// The mirror of the timeout test above: a command that finishes *normally*
    /// owns its descendants. One that backgrounded a child with stdio fully
    /// redirected away from the tool's pipes (a `dev/null` daemon) reports
    /// success and returns — and the guard's drop must NOT kill the
    /// backgrounded child milliseconds after the leader exits. Only the cancel
    /// path (timeout/abort/error) may take the whole tree down.
    #[tokio::test]
    async fn backgrounded_child_survives_a_successful_run() {
        let Some(shell) = test_env::shell() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("grandchild-finished");
        let ctx = ToolContext::new(dir.path().to_path_buf());
        // Background a child with stdio redirected away from the tool's pipes
        // and exit 0 — a normal, successful run, exactly the shape that used to
        // get the child killed on the guard's drop.
        let command = test_env::backgrounded_grandchild(shell, &marker);
        let started = std::time::Instant::now();
        let out = run_streamed_command(
            shell.command(&command),
            &command,
            Duration::from_secs(60),
            false,
            &ctx,
        )
        .await
        .expect("the run completed normally");
        assert!(
            out.passed,
            "a successful run reports success: {}",
            out.output
        );
        assert!(
            test_env::grandchild_finished(&marker, started).await,
            "the backgrounded child was killed by the guard's drop after its \
             leader's run finished normally — release-on-success is missing"
        );
    }

    /// A deadline shorter than the default is raised back to it, and the call is
    /// told so. `timeout_secs` may lengthen a deadline and never shorten it: a
    /// short one cannot make a command finish sooner, only kill one still
    /// working. The note fires even though the command succeeded — the number
    /// the model chose was not the number used, and without saying so the next
    /// call repeats it.
    #[tokio::test]
    async fn a_short_timeout_is_raised_to_the_default_and_said_so() {
        let Some(shell) = test_env::shell() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path().to_path_buf());
        assert!(ctx.enforce_timeout_floor, "a real session always floors");

        let out = ShellTool::new(shell)
            .execute(json!({"command": "echo hi", "timeout_secs": 30}), &ctx)
            .await
            .unwrap();
        assert!(out.contains("hi"), "the output still comes back: {out}");
        assert!(
            out.contains("timeout_secs=30 was raised to the 300s"),
            "{out}"
        );

        // Longer than the default is honoured untouched, and says nothing.
        let out = ShellTool::new(shell)
            .execute(json!({"command": "echo hi", "timeout_secs": 900}), &ctx)
            .await
            .unwrap();
        assert!(
            !out.contains("was raised"),
            "a longer deadline stands: {out}"
        );

        // And an unset one is the default already — not something "raised".
        let out = ShellTool::new(shell)
            .execute(json!({"command": "echo hi"}), &ctx)
            .await
            .unwrap();
        assert!(!out.contains("was raised"), "{out}");
    }

    /// A timeout is a failure, a non-zero exit is an answer, and the tool result
    /// has to tell them apart. A session that set `timeout_secs: 30` on a
    /// three-crate `cargo test` got its suite killed, read the success flag, and
    /// committed — the prose in the body said "timed out" and the flag said
    /// otherwise, and the flag is what gets skimmed.
    #[tokio::test]
    async fn a_timeout_fails_the_call_but_a_non_zero_exit_does_not() {
        if test_env::shell().is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ToolContext::new(dir.path().to_path_buf());
        ctx.enforce_timeout_floor = false;

        // Every shell this machine runs, not only the default: each kills and
        // drains through its own branch below, and on Windows the default is
        // Git Bash, which would leave PowerShell's never run.
        for &shell in Shell::available() {
            // Killed by the deadline: Err, and the partial output survives on it —
            // dropping that would force a re-run of the command that just cost the
            // deadline.
            let timeout_cmd = match shell {
                Shell::Bash | Shell::Posix => "echo starting; sleep 30",
                // PowerShell buffers a pipeline's output until it finishes, so a
                // killed `Write-Output` writes nothing at all; flush the line
                // explicitly, as the unfinished-line case below already does.
                Shell::PowerShell => {
                    "[Console]::Out.Write('starting' + [Environment]::NewLine); \
                     [Console]::Out.Flush(); Start-Sleep -Seconds 30"
                }
            };
            let deadline = test_env::PRINT_THEN_SLEEP_TIMEOUT_SECS;
            let err = ShellTool::new(shell)
                .execute(
                    json!({"command": timeout_cmd, "timeout_secs": deadline}),
                    &ctx,
                )
                .await
                .expect_err("a killed command is not a successful one");
            let msg = err.to_string();
            assert!(
                msg.contains(&format!("timed out after {deadline}s")),
                "{}: {msg}",
                shell.name()
            );
            assert!(
                msg.contains("starting"),
                "{}: partial output must survive: {msg}",
                shell.name()
            );

            // A line the command had not finished is partial output too: it was read
            // into the line buffer but not yet ingested when the deadline fired. The
            // marker is assembled at run time, so only the command's own write can
            // put it in the result.
            let unfinished_cmd = match shell {
                Shell::Bash | Shell::Posix => "printf 'unfinished-%s' line; sleep 30",
                Shell::PowerShell => {
                    "[Console]::Out.Write('unfinished-' + 'line'); [Console]::Out.Flush(); \
                     Start-Sleep -Seconds 30"
                }
            };
            let err = ShellTool::new(shell)
                .execute(
                    json!({"command": unfinished_cmd, "timeout_secs": deadline}),
                    &ctx,
                )
                .await
                .expect_err("a killed command is not a successful one");
            let msg = err.to_string();
            assert!(
                msg.contains("unfinished-line"),
                "{}: an unfinished line must survive the kill: {msg}",
                shell.name()
            );

            // Ran to completion and said no: still Ok. The command answered, and the
            // answer is the output — only the deadline case is unknowable.
            let nonzero_cmd = match shell {
                Shell::Bash | Shell::Posix => "echo nope; exit 3",
                Shell::PowerShell => "Write-Output nope; exit 3",
            };
            let out = ShellTool::new(shell)
                .execute(json!({"command": nonzero_cmd}), &ctx)
                .await
                .expect("a non-zero exit is a result, not a tool failure");
            assert!(
                out.contains("nope") && out.contains("exit status"),
                "{}: {out}",
                shell.name()
            );
        }
    }

    #[tokio::test]
    async fn overflow_pointer_styles_preserve_shell_spool_and_reminder() {
        let Some(shell) = test_env::shell() else {
            return;
        };
        for unix_style_paths in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut ctx = ToolContext::new(dir.path());
            ctx.unix_style_paths = unix_style_paths;
            ctx.max_output_lines = 2;
            let command = match shell {
                Shell::Bash | Shell::Posix => {
                    r#"printf '%s\n' 'C:\head/mixed' second third fourth 'C:\tail/mixed'"#
                }
                Shell::PowerShell => {
                    r#"Write-Output 'C:\head/mixed' second third fourth 'C:\tail/mixed'"#
                }
            };
            let tool = ShellTool::new(shell);
            let out = tool
                .execute(
                    json!({"command": command, "description": "Check spool pointers and reminder"}),
                    &ctx,
                )
                .await
                .unwrap();
            let spool = ctx.spooled_output_for(command).expect("saved output");
            let bytes = b"C:\\head/mixed\nsecond\nthird\nfourth\nC:\\tail/mixed\n";
            assert_eq!(std::fs::read(&spool).unwrap(), bytes);
            let raw = spool.display().to_string();
            let label = if cfg!(windows) {
                if unix_style_paths {
                    raw.replace('\\', "/")
                } else {
                    raw.replace('/', "\\")
                }
            } else {
                raw
            };
            let hint = format!(
                "… [full output (5 lines, {} bytes) saved to {label} — `read` it (with offset/limit) or `grep` it (pattern + path) for the rest, don't re-run] …",
                bytes.len()
            );
            assert_eq!(out, format!("C:\\head/mixed\n\n{hint}"));
            let repeated = tool
                .execute(
                    json!({"command": command, "description": "Check spool pointers and reminder"}),
                    &ctx,
                )
                .await
                .unwrap();
            let reminder = format!(
                "\nnote: this command's full output from an earlier run is saved at {label} — grep/read that file instead of re-running, if you only need a different filter"
            );
            assert!(repeated.ends_with(&reminder), "{repeated}");
            assert_eq!(std::fs::read(&spool).unwrap(), bytes);
        }
    }

    /// Regression (MAJOR): head + hint + tail must be re-trimmed to the
    /// `max_output`/`max_output_lines` budget before returning, not just kept
    /// under the roomy 5x in-memory ring. Before the fix, a 200-byte cap could
    /// come back with a ~200-byte head *and* a ~800-byte tail (the ring's
    /// untrimmed 1x/4x split) plus the hint — up to ~5x the cap, the same
    /// contract every other tool (`truncate_saved`) honours. This pins the
    /// returned size to a tight multiple of the cap, not merely "under 2000
    /// bytes for a 200-byte cap" (10x — loose enough to pass even the bug).
    #[tokio::test]
    async fn bash_output_is_trimmed_to_the_display_budget_not_the_5x_ring() {
        let Some(shell) = test_env::shell() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let mut c = ToolContext::new(dir.path());
        c.max_output = 200;
        c.max_output_lines = 10;

        // 50 lines of ~33 chars each (~1650 bytes total) — comfortably over
        // both caps, and small enough to stay under the 5x in-memory ring too
        // (so this exercises the final display trim, not the ring cap).
        let output_cmd = match shell {
            Shell::Bash | Shell::Posix => {
                "for i in $(seq 1 50); do echo \"line $i: some padding text here\"; done"
            }
            Shell::PowerShell => {
                "for ($i = 1; $i -le 50; $i++) { \"line $($i): some padding text here\" }"
            }
        };
        let result = ShellTool::new(shell)
            .execute(
                serde_json::json!({"command": output_cmd, "description": "Check output trims to the display budget"}),
                &c,
            )
            .await
            .unwrap();

        // A generous but real bound: head (<= max_output/5) + tail
        // (<= max_output - max_output/5) + a hint line that includes an
        // overflow file path. 3x the cap is nowhere near the ~5x (1000+ byte)
        // ring the bug could return, but has headroom for the hint/path text.
        assert!(
            result.len() <= c.max_output * 3,
            "output must be trimmed to the display budget, not the 5x ring: \
             {} bytes for a {}-byte cap:\n{result}",
            result.len(),
            c.max_output
        );
        assert!(
            result.contains("full output") || result.contains("truncated"),
            "truncation marker missing: {result}"
        );
        assert!(result.contains("line 1"), "head not preserved: {result}");
    }

    /// The pipeline split is quote-aware, so the pattern's own `|` is not
    /// mistaken for a pipe — the whole point, since the motivating command is
    /// `cargo nextest run | grep -E 'Summary|FAIL'`. A `||` is an operator, not
    /// a pipeline stage, and a command with no pipe has no tail at all.
    #[test]
    fn the_pipeline_split_ignores_quoted_and_doubled_bars() {
        // The real pipe, not the one inside the pattern.
        let cmd = "cargo nextest run | grep -E 'Summary|FAIL'";
        assert_eq!(base_command(cmd), "cargo nextest run");
        assert_eq!(pipeline_tail(cmd), Some("grep -E 'Summary|FAIL'"));
        assert!(has_grep_tail(cmd));

        // Double quotes hide a bar the same way.
        assert_eq!(
            base_command("cargo test | rg \"a|b\""),
            "cargo test",
            "a double-quoted bar is not a pipe"
        );

        // `||` is an or, so there is no pipeline here.
        assert_eq!(last_top_level_pipe("make || echo failed"), None);
        assert_eq!(base_command("make || echo failed"), "make || echo failed");
        assert!(!has_grep_tail("make || grep x"));

        // No pipe at all: the base is the whole command, no tail.
        assert_eq!(base_command("  cargo nextest run  "), "cargo nextest run");
        assert_eq!(pipeline_tail("cargo nextest run"), None);
        assert!(!has_grep_tail("cargo nextest run"));

        // A non-grep tail, and a grep reached by path, are both classified right.
        assert!(!has_grep_tail("cargo test | tail -5"));
        assert!(has_grep_tail("cargo test | /usr/bin/grep -q foo"));
    }

    /// A pipeline ending in `grep` that matched nothing exits 1 — and a model
    /// reading that as "the build failed" re-runs the whole suite. The note says
    /// which exit 1 this is. The exit status itself is untouched.
    #[tokio::test]
    async fn a_grep_tail_that_matched_nothing_is_annotated() {
        let Some(shell) = test_env::shell() else {
            return;
        };
        if shell.is_powershell() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let c = ToolContext::new(dir.path());
        async fn run(shell: Shell, c: &ToolContext, cmd: &str) -> String {
            ShellTool::new(shell)
                .execute(serde_json::json!({"command": cmd}), c)
                .await
                .unwrap()
        }

        // Upstream succeeded and wrote to stderr (as `cargo` does); the grep
        // matched nothing, so stdout is empty and the pipeline exits 1.
        let out = run(
            shell,
            &c,
            "printf 'building\\n' >&2; printf 'ok\\n' | grep -E 'Summary|FAIL'",
        )
        .await;
        assert!(
            out.contains("exit status: 1"),
            "status still reported: {out}"
        );
        assert!(
            out.contains("the trailing grep matched nothing"),
            "the no-match note is missing: {out}"
        );

        // The grep matched, so exit 0 — nothing to explain.
        let out = run(shell, &c, "printf 'ok\\n' | grep ok").await;
        assert!(
            !out.contains("matched nothing"),
            "a matching grep needs no note: {out}"
        );

        // Exit 1 from something that isn't a grep tail means what it says.
        let out = run(shell, &c, "printf 'ok\\n' | tail -1; exit 1").await;
        assert!(out.contains("exit status: 1"), "{out}");
        assert!(
            !out.contains("matched nothing"),
            "a non-grep tail must not be excused: {out}"
        );

        // A grep that *did* print matches while something else failed keeps a
        // plain exit 1: stdout is non-empty, so the no-match story is false.
        let out = run(shell, &c, "printf 'ok\\n' | grep ok && exit 1").await;
        assert!(
            !out.contains("matched nothing"),
            "grep printed matches — the note would be a lie: {out}"
        );
    }

    /// A command whose output spilled to a file is remembered by its base (the
    /// command minus its trailing filter), so re-running it under a different
    /// `grep` is answered with the spool path instead of paying for the run
    /// again. A different command gets no note.
    #[tokio::test]
    async fn a_re_run_of_a_spilled_command_is_pointed_back_at_the_spool() {
        let Some(shell) = test_env::shell() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let mut c = ToolContext::new(dir.path());
        // Tiny caps so a small command overflows and spills.
        c.max_output = 200;
        c.max_output_lines = 10;
        let expensive = match shell {
            Shell::Bash | Shell::Posix => {
                "for i in $(seq 1 50); do echo \"line $i: padding text\"; done"
            }
            Shell::PowerShell => "for ($i = 1; $i -le 50; $i++) { \"line $($i): padding text\" }",
        };

        let out = ShellTool::new(shell)
            .execute(serde_json::json!({"command": expensive}), &c)
            .await
            .unwrap();
        assert!(out.contains("full output"), "the run must spill: {out}");
        assert!(
            !out.contains("earlier run"),
            "the first run has nothing to point back at: {out}"
        );
        let spool = c
            .spooled_output_for(expensive)
            .expect("the spill was recorded under the command's base");

        // Same work, different trailing filter: the note names the spool file.
        let out = ShellTool::new(shell)
            .execute(
                serde_json::json!({"command": format!("{expensive} | grep 'line 7:'")}),
                &c,
            )
            .await
            .unwrap();
        assert!(
            out.contains("full output from an earlier run is saved at")
                && out.contains(&crate::display_path(&spool, c.unix_style_paths)),
            "the re-run must be pointed at the spool: {out}"
        );

        // A different command is a different question — no note.
        let out = ShellTool::new(shell)
            .execute(serde_json::json!({"command": "echo unrelated"}), &c)
            .await
            .unwrap();
        assert!(
            !out.contains("earlier run"),
            "an unrelated command must not be nudged: {out}"
        );
    }

    /// The spool history is bounded and newest-wins: `SPOOL_MEMORY` entries, the
    /// oldest evicted, and a fresh run of the same base replacing its own older
    /// path rather than accumulating.
    #[test]
    fn the_spool_history_is_bounded_and_newest_wins() {
        let dir = tempfile::tempdir().unwrap();
        let c = ToolContext::new(dir.path());
        let spool = |n: usize| {
            let p = dir.path().join(format!("spool-{n}.txt"));
            std::fs::write(&p, "x").unwrap();
            p
        };

        for n in 0..crate::SPOOL_MEMORY + 2 {
            c.note_spooled_command(&format!("cmd {n}"), &spool(n));
        }
        assert_eq!(
            c.spooled_commands.lock().unwrap().len(),
            crate::SPOOL_MEMORY,
            "history stays bounded"
        );
        assert!(
            c.spooled_output_for("cmd 0").is_none(),
            "the oldest entry was evicted"
        );
        assert!(
            c.spooled_output_for(&format!("cmd {}", crate::SPOOL_MEMORY + 1))
                .is_some(),
            "the newest entry is kept"
        );

        // Re-running the same base replaces its entry with the newer spool.
        let newer = spool(99);
        c.note_spooled_command("cmd 5 | grep x", &newer);
        assert_eq!(
            c.spooled_output_for("cmd 5").as_deref(),
            Some(newer.as_path())
        );
        assert_eq!(
            c.spooled_commands
                .lock()
                .unwrap()
                .iter()
                .filter(|(base, _)| base == "cmd 5")
                .count(),
            1,
            "one entry per base, not one per run"
        );

        // A spool that has since been cleaned up is reported as absent rather
        // than as a path that would fail to open.
        std::fs::remove_file(&newer).unwrap();
        assert!(c.spooled_output_for("cmd 5").is_none());
    }

    /// `cap_display` keeps whole lines within both a byte and a line budget,
    /// taking from the front for `head` and the back for `tail`, and never
    /// panics or produces something absurd when a single line alone exceeds
    /// the byte budget.
    #[test]
    fn cap_display_bounds_bytes_and_lines_from_either_end() {
        let text = "one\ntwo\nthree\nfour\nfive";
        let head = cap_display(text, 100, 2, false);
        assert_eq!(head, "one\ntwo");
        let tail = cap_display(text, 100, 2, true);
        assert_eq!(tail, "four\nfive");

        // A single line wider than the byte budget is capped, not dropped.
        let one_long_line = "a".repeat(50);
        let capped = cap_display(&one_long_line, 10, 5, false);
        assert_eq!(capped.len(), 10);
    }

    async fn wait_bg_done(ctx: &ToolContext, id: u64, max: Duration) -> crate::BackgroundTask {
        let deadline = std::time::Instant::now() + max;
        loop {
            if let Some(task) = ctx
                .background_tasks
                .lock()
                .unwrap()
                .iter()
                .find(|t| t.id == id && t.done)
                .cloned()
            {
                return task;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "background command #{id} did not finish within {max:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn parse_bg_id(ack: &str) -> u64 {
        let rest = ack.split('#').nth(1).expect("ack should contain #<id>");
        rest.chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse()
            .expect("numeric id after #")
    }

    #[tokio::test]
    async fn background_shell_runs_detached_and_populates_result() {
        let Some(shell) = Shell::detect() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ToolContext::new(dir.path());
        ctx.enforce_timeout_floor = false;
        let tool = ShellTool::new(shell);

        let ack = tool
            .execute(
                json!({
                    "command": "echo bg-hello",
                    "background": true,
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(ack.contains("started background command #"), "{ack}");
        assert!(ack.contains("(normal)"), "{ack}");
        let id = parse_bg_id(&ack);

        let task = wait_bg_done(&ctx, id, Duration::from_secs(10)).await;
        assert_eq!(task.kind, crate::BackgroundKind::Command);
        assert_eq!(task.command_type, crate::ShellCommandType::Normal);
        assert_eq!(task.label, "shell: echo bg-hello");
        assert!(task.done && !task.delivered && !task.cancelled);
        let result = task.result.as_deref().unwrap_or("");
        assert!(result.contains("bg-hello"), "{result}");
        assert!(result.contains("[exit status: 0]"), "{result}");
    }

    #[tokio::test]
    async fn background_shell_guardrail_fails_synchronously_without_registering() {
        let Some(shell) = Shell::detect() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        // Guardrails only run in a confined session; `none`/yolo skips them.
        let mut ctx = ToolContext::new(dir.path());
        ctx.sandbox = std::sync::Arc::new(crate::SandboxPolicy::for_agent(
            crate::SandboxMode::Write,
            dir.path(),
            &[],
        ));
        let tool = ShellTool::new(shell);

        let err = tool
            .execute(
                json!({
                    "command": "git push --force origin main",
                    "background": true,
                }),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("command blocked"), "{err}");
        assert!(
            ctx.background_tasks.lock().unwrap().is_empty(),
            "blocked command must not create a BackgroundTask"
        );
    }

    /// Yolo (`sandbox = "none"`) is the explicit no-guardrails mode: a command the
    /// built-in rules block under `Write` runs there, while the same command is
    /// still refused with "command blocked" in a confined session.
    ///
    /// The trailing `echo` is what makes "actually ran" observable: under `Write`
    /// nothing spawns, so its marker never reaches the output.
    #[tokio::test]
    async fn yolo_shell_skips_builtin_guardrails_but_write_mode_keeps_them() {
        let Some(shell) = Shell::detect() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let tool = ShellTool::new(shell);
        let command = "git stash drop; echo yolo-guardrail-ran";

        // Default (unconfined) context: mode None, the built-in guardrails loaded.
        let mut yolo = ToolContext::new(dir.path());
        yolo.enforce_timeout_floor = false;
        assert_eq!(yolo.sandbox.mode, crate::SandboxMode::None);
        let out = tool
            .execute(json!({ "command": command }), &yolo)
            .await
            .expect("yolo mode must not reject a guarded command");
        assert!(!out.contains("command blocked"), "{out}");
        assert!(out.contains("yolo-guardrail-ran"), "{out}");

        let mut confined = ToolContext::new(dir.path());
        confined.enforce_timeout_floor = false;
        confined.sandbox = std::sync::Arc::new(crate::SandboxPolicy::for_agent(
            crate::SandboxMode::Write,
            dir.path(),
            &[],
        ));
        let err = tool
            .execute(json!({ "command": command }), &confined)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("command blocked"), "{err}");
    }

    /// The same for a user's `[[guardrails]]` rule: it blocks in a confined
    /// session, and Yolo skips it too.
    #[tokio::test]
    async fn yolo_shell_skips_configured_guardrails() {
        let Some(shell) = Shell::detect() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let tool = ShellTool::new(shell);
        let command = "echo hrdr-configured-rule; echo yolo-guardrail-ran";
        let rails = vec![
            crate::Guardrail::new("hrdr-configured-rule", "blocked by a configured rule").unwrap(),
        ];

        let mut yolo = ToolContext::new(dir.path());
        yolo.enforce_timeout_floor = false;
        yolo.guardrails = std::sync::Arc::new(rails.clone());
        assert_eq!(yolo.sandbox.mode, crate::SandboxMode::None);
        let out = tool
            .execute(json!({ "command": command }), &yolo)
            .await
            .expect("yolo mode must not reject a configured-rule command");
        assert!(!out.contains("command blocked"), "{out}");
        assert!(out.contains("yolo-guardrail-ran"), "{out}");

        // The rule really does match — otherwise "skipped in yolo" would prove
        // nothing.
        let mut confined = ToolContext::new(dir.path());
        confined.enforce_timeout_floor = false;
        confined.guardrails = std::sync::Arc::new(rails);
        confined.sandbox = std::sync::Arc::new(crate::SandboxPolicy::for_agent(
            crate::SandboxMode::Write,
            dir.path(),
            &[],
        ));
        let err = tool
            .execute(json!({ "command": command }), &confined)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("command blocked"), "{err}");
        assert!(err.contains("blocked by a configured rule"), "{err}");
    }

    #[tokio::test]
    async fn background_shell_cancel_notify_terminates_without_result() {
        let Some(shell) = Shell::detect() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ToolContext::new(dir.path());
        ctx.enforce_timeout_floor = false;
        let tool = ShellTool::new(shell);

        let sleep_cmd = if shell.is_powershell() {
            "Start-Sleep -Seconds 30"
        } else {
            "sleep 30"
        };
        let ack = tool
            .execute(
                json!({
                    "command": sleep_cmd,
                    "background": true,
                }),
                &ctx,
            )
            .await
            .unwrap();
        let id = parse_bg_id(&ack);

        let started = std::time::Instant::now();
        let notify = {
            let mut v = ctx.background_tasks.lock().unwrap();
            let entry = v.iter_mut().find(|t| t.id == id).unwrap();
            entry.cancelled = true;
            entry.done = true;
            entry.cancel_notify.clone().expect("cancel_notify set")
        };
        notify.notify_waiters();

        // Give the spawned task a brief window to react to cancellation and
        // verify it neither lingers nor populates a result.
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(started.elapsed() < Duration::from_secs(5));
        let entry = ctx
            .background_tasks
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.id == id)
            .cloned()
            .unwrap();
        assert!(entry.cancelled);
        assert!(
            entry.result.is_none(),
            "cancelled command must not deliver a result"
        );
    }

    #[tokio::test]
    async fn background_shell_parses_watch_and_verify_types() {
        let Some(shell) = Shell::detect() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ToolContext::new(dir.path());
        ctx.enforce_timeout_floor = false;
        let tool = ShellTool::new(shell);

        let watch_ack = tool
            .execute(
                json!({
                    "command": "echo watch-ok",
                    "background": true,
                    "type": "watch",
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(watch_ack.contains("(watch)"), "{watch_ack}");
        let watch_id = parse_bg_id(&watch_ack);

        let verify_ack = tool
            .execute(
                json!({
                    "command": "echo verify-ok",
                    "background": true,
                    "type": "verify",
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(verify_ack.contains("(verify)"), "{verify_ack}");
        let verify_id = parse_bg_id(&verify_ack);

        let watch_task = wait_bg_done(&ctx, watch_id, Duration::from_secs(10)).await;
        assert_eq!(watch_task.command_type, crate::ShellCommandType::Watch);
        assert!(
            watch_task.label.starts_with("watch: "),
            "{}",
            watch_task.label
        );

        let verify_task = wait_bg_done(&ctx, verify_id, Duration::from_secs(10)).await;
        assert_eq!(verify_task.command_type, crate::ShellCommandType::Verify);
        assert!(
            verify_task.label.starts_with("verify: "),
            "{}",
            verify_task.label
        );
    }

    #[test]
    fn shell_is_detachable_and_labels_calls_like_a_background_command() {
        let tool = ShellTool::new(Shell::Bash);
        assert!(tool.detachable());

        // The exact label `start_background_command` writes for the same args
        // (one type per prefix), including the existing byte-based truncation.
        for (args, expected) in [
            (
                json!({"command": "  ls -la  "}),
                "shell: ls -la".to_string(),
            ),
            (
                json!({"command": "cargo test", "type": "watch"}),
                "watch: cargo test".to_string(),
            ),
            (
                json!({"command": "cargo test", "type": "verify"}),
                "verify: cargo test".to_string(),
            ),
            (
                json!({"command": "echo one\necho two"}),
                "shell: echo one echo two".to_string(),
            ),
            (
                json!({"command": "x".repeat(80)}),
                format!(
                    "shell: {}  … [output truncated, 20 bytes omitted]",
                    "x".repeat(60)
                ),
            ),
        ] {
            assert_eq!(tool.background_label(&args, true), expected);
        }
    }

    /// A background command whose output overflows its display cap — even when
    /// the caller's `max_output` exceeds `COMMAND_REPORT_MAX_BYTES` (as `!command`
    /// and raised `tool_max_bytes` configs do) — must be truncated once so the
    /// delivered report keeps the `overflow_preview` spool pointer to the full
    /// output on disk.
    #[tokio::test]
    async fn overflowing_background_command_preserves_spool_pointer() {
        let Some(shell) = Shell::detect() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let mut payload = String::new();
        for i in 1..=1200 {
            use std::fmt::Write;
            let _ = writeln!(
                payload,
                "line-{i:04}-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
            );
        }
        assert!(payload.len() > super::COMMAND_REPORT_MAX_BYTES * 2);
        std::fs::write(dir.path().join("big.txt"), &payload).unwrap();

        let command = match shell {
            Shell::Bash | Shell::Posix => "cat big.txt",
            Shell::PowerShell => "Get-Content big.txt",
        };
        let mut ctx = ToolContext::new(dir.path());
        ctx.enforce_timeout_floor = false;
        // Larger than `COMMAND_REPORT_MAX_BYTES`: the old post-hoc
        // `truncate_middle` pass cut the middle right where `overflow_preview`
        // placed the spool pointer.
        ctx.max_output = super::COMMAND_REPORT_MAX_BYTES * 2;
        ctx.max_output_lines = 5_000;
        let tool = ShellTool::new(shell);

        let ack = tool
            .execute(
                json!({
                    "command": command,
                    "background": true,
                    "description": "Check background overflow keeps the spool pointer",
                }),
                &ctx,
            )
            .await
            .unwrap();
        let id = parse_bg_id(&ack);

        let task = wait_bg_done(&ctx, id, Duration::from_secs(10)).await;
        assert!(task.done && !task.cancelled);
        let result = task.result.as_deref().expect("background result");

        assert!(
            result.len() <= super::COMMAND_REPORT_MAX_BYTES + 2_000,
            "delivered result stays bounded near COMMAND_REPORT_MAX_BYTES: {} bytes",
            result.len()
        );
        assert!(result.contains("line-0001-"), "head preserved: {result}");
        assert!(result.contains("line-1200-"), "tail preserved: {result}");
        assert!(
            result.contains("[exit status: 0]"),
            "exit status preserved: {result}"
        );

        let spool = ctx
            .spooled_output_for(command)
            .expect("background run recorded its overflow spool");
        let expected_pointer = format!(
            "saved to {}",
            crate::display_path(&spool, ctx.unix_style_paths)
        );
        assert!(
            result.contains("full output (") && result.contains(&expected_pointer),
            "delivered result preserves spool pointer {expected_pointer:?}: {result}"
        );
        assert_eq!(
            std::fs::read(&spool).expect("read complete spool file"),
            payload.as_bytes(),
            "spool file holds the complete output"
        );
        let _ = std::fs::remove_file(&spool);
    }

    fn run_git_checked(dir: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn git_branch_exists(dir: &std::path::Path, branch: &str) -> bool {
        std::process::Command::new("git")
            .current_dir(dir)
            .args(["rev-parse", "--verify", &format!("refs/heads/{branch}")])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn init_git_repo_with_unmerged_branches(dir: &std::path::Path, branches: &[&str]) {
        run_git_checked(dir, &["init", "-b", "main"]);
        std::fs::write(dir.join("README.md"), "init\n").unwrap();
        run_git_checked(dir, &["add", "README.md"]);
        run_git_checked(dir, &["commit", "-m", "initial"]);
        for branch in branches {
            run_git_checked(dir, &["checkout", "-b", branch, "main"]);
            let file = format!("{branch}.txt");
            std::fs::write(dir.join(&file), "unmerged\n").unwrap();
            run_git_checked(dir, &["add", &file]);
            run_git_checked(dir, &["commit", "-m", branch]);
        }
        run_git_checked(dir, &["checkout", "main"]);
    }

    fn confined_ctx(dir: &std::path::Path) -> ToolContext {
        let mut ctx = ToolContext::new(dir);
        ctx.enforce_timeout_floor = false;
        ctx.sandbox = std::sync::Arc::new(crate::SandboxPolicy::for_agent(
            crate::SandboxMode::Write,
            dir,
            &[],
        ));
        ctx
    }

    #[tokio::test]
    async fn destructive_git_branch_delete_without_ask_queue_is_blocked() {
        let Some(shell) = Shell::detect() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let tool = ShellTool::new(shell);
        let ctx = confined_ctx(dir.path());
        assert!(ctx.ask.is_none());

        for cmd in [
            "git branch -D task-x",
            "git push origin --delete task-x",
            "git push origin :task-x",
        ] {
            let err = tool
                .execute(json!({ "command": cmd }), &ctx)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("command blocked"), "{cmd}: {err}");
            assert!(err.contains("no interactive user"), "{cmd}: {err}");
        }
    }

    #[tokio::test]
    async fn destructive_git_branch_delete_executes_when_approved_and_prompts_again_next_call() {
        let Some(shell) = Shell::detect() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        init_git_repo_with_unmerged_branches(dir.path(), &["unmerged-1", "unmerged-2"]);
        let tool = ShellTool::new(shell);
        let mut ctx = confined_ctx(dir.path());
        let (queue, mut rx) = crate::AskQueue::channel();
        ctx.ask = Some(queue);

        let approver = tokio::spawn(async move {
            for expected_cmd in ["git branch -D unmerged-1", "git branch -D unmerged-2"] {
                let req = rx.recv().await.expect("expected approval prompt");
                assert!(req.question.contains(expected_cmd), "{}", req.question);
                assert_eq!(req.options, vec!["Deny", "Allow once"]);
                req.reply
                    .send(crate::AskReply::Chosen {
                        option: 2,
                        text: "Allow once".into(),
                    })
                    .unwrap();
            }
        });

        let out1 = tool
            .execute(json!({ "command": "git branch -D unmerged-1" }), &ctx)
            .await
            .expect("first approved force-delete should succeed");
        assert!(out1.contains("Deleted branch unmerged-1"), "{out1}");
        assert!(!git_branch_exists(dir.path(), "unmerged-1"));

        // Second call MUST prompt again (per-call approval, never remembered).
        let out2 = tool
            .execute(json!({ "command": "git branch -D unmerged-2" }), &ctx)
            .await
            .expect("second approved force-delete should succeed");
        assert!(out2.contains("Deleted branch unmerged-2"), "{out2}");
        assert!(!git_branch_exists(dir.path(), "unmerged-2"));

        approver.await.unwrap();
    }

    #[tokio::test]
    async fn destructive_git_branch_delete_does_not_execute_when_denied_or_cancelled() {
        let Some(shell) = Shell::detect() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        init_git_repo_with_unmerged_branches(dir.path(), &["keep-me"]);
        let tool = ShellTool::new(shell);
        let mut ctx = confined_ctx(dir.path());
        let (queue, mut rx) = crate::AskQueue::channel();
        ctx.ask = Some(queue);

        let responder = tokio::spawn(async move {
            // 1. Explicit Deny
            let req = rx.recv().await.expect("deny prompt");
            assert_eq!(req.options, vec!["Deny", "Allow once"]);
            req.reply
                .send(crate::AskReply::Chosen {
                    option: 1,
                    text: "Deny".into(),
                })
                .unwrap();

            // 2. Cancelled (Esc)
            let req = rx.recv().await.expect("cancel prompt");
            req.reply.send(crate::AskReply::Cancelled).unwrap();

            // 3. ChatAboutIt
            let req = rx.recv().await.expect("chat prompt");
            req.reply.send(crate::AskReply::ChatAboutIt).unwrap();

            // 4. Dropped reply channel
            let req = rx.recv().await.expect("dropped prompt");
            drop(req.reply);
        });

        for expected_substr in ["denied", "cancelled", "chat", "channel closed"] {
            let err = tool
                .execute(json!({ "command": "git branch -D keep-me" }), &ctx)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("command blocked"), "{err}");
            assert!(err.contains(expected_substr), "{err}");
            assert!(
                git_branch_exists(dir.path(), "keep-me"),
                "denied/cancelled delete must not execute"
            );
        }

        responder.await.unwrap();
    }

    #[tokio::test]
    async fn plain_git_branch_delete_runs_without_prompting_ask_queue() {
        let Some(shell) = Shell::detect() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        init_git_repo_with_unmerged_branches(dir.path(), &[]);
        run_git_checked(dir.path(), &["branch", "merged-branch"]);
        let tool = ShellTool::new(shell);
        let mut ctx = confined_ctx(dir.path());
        let (queue, mut rx) = crate::AskQueue::channel();
        ctx.ask = Some(queue);

        let out = tool
            .execute(json!({ "command": "git branch -d merged-branch" }), &ctx)
            .await
            .expect("plain git branch -d must run without prompting");
        assert!(out.contains("Deleted branch merged-branch"), "{out}");
        assert!(!git_branch_exists(dir.path(), "merged-branch"));
        assert!(
            rx.try_recv().is_err(),
            "plain git branch -d must not send any AskRequest"
        );
    }

    #[tokio::test]
    async fn hard_blocked_command_combining_branch_delete_never_prompts_ask_queue() {
        let Some(shell) = Shell::detect() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let tool = ShellTool::new(shell);
        let mut ctx = confined_ctx(dir.path());
        let (queue, mut rx) = crate::AskQueue::channel();
        ctx.ask = Some(queue);

        let err = tool
            .execute(
                json!({ "command": "git push --force --delete origin task-x" }),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("command blocked"), "{err}");
        assert!(err.contains("force-push"), "{err}");
        assert!(
            rx.try_recv().is_err(),
            "hard-blocked command must not prompt AskQueue"
        );
    }
}
