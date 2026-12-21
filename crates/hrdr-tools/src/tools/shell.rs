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
mod tests;
