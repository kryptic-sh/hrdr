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
    pub(super) fn runs(self) -> bool {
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
    /// per process (see [`crate::proc::find_program`] for why a bare name is
    /// not good enough on Windows). Falls back to the bare program name when
    /// [`Shell::resolved`] found nothing — on Unix the OS would then search
    /// `PATH` itself rather than fail to spawn. Callers take a shell from
    /// [`Shell::available`].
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
                crate::proc::find_program(self.program(), None)
            })
            .as_deref()
    }

    pub(super) fn powershell_prelude() -> &'static str {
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
    pub(super) fn invocation_with(self, command: &str, through_env: bool) -> ShellInvocation {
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
pub(super) fn git_bash() -> Option<std::path::PathBuf> {
    /// Levels above `git --exec-path` that may hold Git's `bin` directory.
    const EXEC_PATH_DEPTH: usize = 4;

    if let Some(search) = crate::proc::absolute_path(&std::env::var_os("PATH").unwrap_or_default())
        && let Ok(found) = which::which_in_all(
            "bash",
            Some(search.as_os_str()),
            std::env::current_dir().unwrap_or_default(),
        )
    {
        let mut found = found;
        if let Some(bash) = found.find(|path| !is_wsl_launcher(path)) {
            return Some(bash);
        }
    }
    let git = crate::proc::find_program("git", None)?;
    let output = std::process::Command::new(git)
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
pub(super) fn is_wsl_launcher(path: &std::path::Path) -> bool {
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
pub(super) const SHELL_SCRIPT_VAR: &str = "HRDR_SHELL_SCRIPT";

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
pub(super) const MSYS_COMMAND_ARG: &str = "eval ${HRDR_SHELL_SCRIPT:-exit 125}";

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
pub(super) const MSYS_COMMAND_SCRIPT: &str = r#"hrdr_shell_command=$HRDR_SHELL_COMMAND; unset HRDR_SHELL_COMMAND HRDR_SHELL_SCRIPT; eval "$hrdr_shell_command""#;

/// What a shell is handed for one command ([`Shell::invocation`]): the
/// arguments after its program, and the environment variables the command
/// travels in, where it does.
pub(crate) struct ShellInvocation {
    pub(crate) args: Vec<String>,
    pub(super) env: Vec<(&'static str, String)>,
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
