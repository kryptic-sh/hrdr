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
        Shell::Posix => "i=0; while [ $i -lt 52 ]; do printf 'x\\n'; i=$((i+1)); done".to_string(),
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

mod repeating_watch;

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
        let mut expected: Vec<String> = shell.invoke_args().iter().map(|a| a.to_string()).collect();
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
/// forking `node` is the motivating case — this stands a backgrounded
/// [`Grandchild`](test_env::Grandchild) in for `node` and checks it's
/// actually dead, not just `bash`.
///
/// Without the process-group kill, `child.kill()` alone reaps only
/// `bash`; the grandchild — same process group, same session, no
/// controlling terminal to notice `bash` is gone — keeps running, and
/// would answer when asked.
#[tokio::test]
async fn timeout_kills_the_whole_process_tree_not_just_the_leader() {
    let Some(shell) = test_env::shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let grandchild = test_env::Grandchild::new(dir.path());

    // Background a grandchild (standing in for a long-lived `node` server),
    // then block in the foreground on a sleep of our own so the leader is
    // still alive when the one-second timeout below fires.
    let command = grandchild.under_a_busy_leader(shell);

    // A one-second deadline is the whole point of this test, so opt out of
    // the floor that would otherwise raise it to the default.
    let mut ctx = ToolContext::new(dir.path().to_path_buf());
    ctx.enforce_timeout_floor = false;
    let tool = ShellTool::new(shell);
    let run = tool.execute(json!({"command": command, "timeout_secs": 1}), &ctx);
    let (result, ()) = tokio::join!(biased; run, grandchild.block_until_running());
    let err = result.expect_err("a killed command is not a successful one");
    let out = err.to_string();
    assert!(out.contains("timed out"), "{out}");

    assert!(
        !grandchild.is_alive().await,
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
    let grandchild = test_env::Grandchild::new(dir.path());
    let ctx = ToolContext::new(dir.path().to_path_buf());
    // Background a child with stdio redirected away from the tool's pipes
    // and exit 0 once it runs — a normal, successful run, exactly the shape
    // that used to get the child killed on the guard's drop.
    let command = grandchild.left_by_its_leader(shell);
    let out = run_streamed_command(
        shell.command(&command),
        &command,
        Duration::from_secs(60),
        false,
        super::RunPlace::Foreground,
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
        grandchild.is_alive().await,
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

/// A command that waits on a lock spends its deadline doing nothing. In the
/// foreground an agent woken by its report or whose `hrdr run` waits for it is
/// pointed at the background; a sub-agent, which nothing wakes, is pointed at
/// the foreground with a larger `timeout_secs`. A command already in the
/// background is sent to neither.
#[tokio::test]
async fn foreground_timeout_advice_follows_after_turn_end_and_background_never_suggests_it() {
    use crate::AfterTurnEnd;

    let Some(shell) = test_env::shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = ToolContext::new(dir.path());
    ctx.enforce_timeout_floor = false;
    let tool = ShellTool::new(shell);
    let command = if shell.is_powershell() {
        "Start-Sleep -Seconds 30"
    } else {
        "sleep 30"
    };

    for after_turn_end in [
        AfterTurnEnd::NotWoken,
        AfterTurnEnd::WaitedFor,
        AfterTurnEnd::Woken,
    ] {
        ctx.after_turn_end = after_turn_end;
        let foreground = tool
            .execute(json!({"command": command, "timeout_secs": 1}), &ctx)
            .await
            .expect_err("the command is killed at its deadline")
            .to_string();
        assert!(foreground.contains("timed out after 1s"), "{foreground}");
        assert!(
            foreground.contains("waiting on a lock or a queue")
                && foreground.contains("timeout_secs that covers the wait"),
            "{after_turn_end:?}: {foreground}"
        );
        if after_turn_end == AfterTurnEnd::NotWoken {
            assert!(
                foreground.contains("in the foreground with a larger timeout_secs")
                    && !foreground.contains("`background: true`"),
                "{foreground}"
            );
        } else {
            assert!(foreground.contains("`background: true`"), "{foreground}");
        }

        let ack = tool
            .execute(
                json!({"command": command, "timeout_secs": 1, "background": true}),
                &ctx,
            )
            .await
            .unwrap();
        let task = wait_bg_done(&ctx, parse_bg_id(&ack), Duration::from_secs(20)).await;
        let background = task.result.unwrap_or_default();
        assert!(background.contains("timed out after 1s"), "{background}");
        assert!(!background.contains("background: true"), "{background}");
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
            "… [full output (5 lines, {} bytes) saved to {label} — `read` it (with offset/limit) or search it for the rest, don't re-run] …",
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

/// The shell tool records a failure as a signal on its context — exit code,
/// timeout, sandbox — and records nothing for a success or a grep tail that
/// matched nothing. The agent reads this signal instead of parsing result
/// text, so the marker and the signal stay in one place.
#[tokio::test]
async fn shell_failure_is_a_signal_not_a_marker_match() {
    let Some(shell) = test_env::shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = ToolContext::new(dir.path());
    ctx.enforce_timeout_floor = false;
    let tool = ShellTool::new(shell);

    let out = tool
        .execute(json!({"command": "exit 3"}), &ctx)
        .await
        .unwrap();
    assert!(out.contains("exit status: 3"), "{out}");
    assert!(ctx.shell_failure());

    let ok_cmd = match shell {
        Shell::Bash | Shell::Posix => "true",
        Shell::PowerShell => "$true",
    };
    tool.execute(json!({"command": ok_cmd}), &ctx)
        .await
        .unwrap();
    assert!(
        !ctx.shell_failure(),
        "a successful command records no shell failure"
    );

    if !shell.is_powershell() {
        let out = tool
            .execute(json!({"command": "printf 'ok\\n' | grep zzz"}), &ctx)
            .await
            .unwrap();
        assert!(out.contains("matched nothing"), "{out}");
        assert!(
            !ctx.shell_failure(),
            "a grep tail that matched nothing is not a shell failure"
        );
    }

    let timeout_cmd = match shell {
        Shell::Bash | Shell::Posix => "sleep 30",
        Shell::PowerShell => "Start-Sleep -Seconds 30",
    };
    let err = tool
        .execute(json!({"command": timeout_cmd, "timeout_secs": 1}), &ctx)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("timed out"), "{err}");
    assert!(ctx.shell_failure());
}

/// A trailing echo whose non-zero status is reported in a displayed line is
/// still a shell failure, while the tool's result text and `Ok` stay unchanged.
#[tokio::test]
async fn an_echoed_nonzero_status_is_a_shell_failure() {
    use crate::Tool;
    let Some(shell) = test_env::shell() else {
        return;
    };
    let command = match shell {
        super::Shell::Bash | super::Shell::Posix => "false; echo \"exit=$?\"",
        super::Shell::PowerShell => "$global:LASTEXITCODE = 1; echo \"exit=$LASTEXITCODE\"",
    };
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = crate::ToolContext::new(dir.path());
    ctx.enforce_timeout_floor = false;
    let tool = super::ShellTool::new(shell);
    let out = tool
        .execute(
            serde_json::json!({"command": command, "description": "check"}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(out.contains("exit=1"), "{out}");
    assert!(
        !out.contains("exit status:"),
        "the shell call itself exited 0: {out}"
    );
    assert!(
        ctx.shell_failure(),
        "the printed status is the failure signal"
    );
}

/// The echoed status line is matched as it is ingested, so display caps and a
/// spill file cannot hide it from the failure signal.
#[tokio::test]
async fn an_echoed_nonzero_status_survives_spill_limits() {
    use crate::Tool;
    let Some(shell) = test_env::shell() else {
        return;
    };
    if shell.is_powershell() {
        return;
    }
    let command = "i=0; while [ \"$i\" -lt 100 ]; do echo \"filler $i\"; \
                   i=$((i+1)); done; sh -c 'exit 1'; echo \"exit=$?\"; \
                   i=0; while [ \"$i\" -lt 100 ]; do echo \"tail $i\"; \
                   i=$((i+1)); done";
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = crate::ToolContext::new(dir.path());
    ctx.enforce_timeout_floor = false;
    ctx.max_output = 200;
    ctx.max_output_lines = 10;
    let tool = super::ShellTool::new(shell);
    let out = tool
        .execute(
            serde_json::json!({"command": command, "description": "spill"}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(
        !out.contains("exit=1"),
        "the echoed failure line is hidden by the display caps: {out}"
    );
    assert!(ctx.shell_failure(), "ingest still saw the hidden line");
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

/// The shell's streaming spill uses the same short `<label>-<n>.txt` naming as
/// the shared overflow helper — no timestamp to miscopy.
#[tokio::test]
async fn shell_spill_file_name_is_label_and_counter_only() {
    let Some(shell) = test_env::shell() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut c = ToolContext::new(dir.path());
    c.max_output = 200;
    c.max_output_lines = 10;
    let command = match shell {
        Shell::Bash | Shell::Posix => {
            "for i in $(seq 1 50); do echo \"line $i: padding text\"; done"
        }
        Shell::PowerShell => "for ($i = 1; $i -le 50; $i++) { \"line $($i): padding text\" }",
    };
    // Bracket the run with files from the same helper: if the shell took its
    // number from the shared counter, its number lies strictly between these
    // two. A private counter or a timestamp would fall outside.
    let number_of = |path: &std::path::Path| -> u64 {
        let name = path.file_name().unwrap().to_str().unwrap();
        name.strip_prefix("shell-")
            .and_then(|rest| rest.strip_suffix(".txt"))
            .unwrap_or_else(|| panic!("expected shell-<n>.txt, got {name}"))
            .parse()
            .unwrap_or_else(|_| panic!("expected a decimal counter in {name}"))
    };
    let spill_dir = crate::tool_output_dir();
    let (before, before_file) = crate::create_overflow_file(&spill_dir, "shell").unwrap();
    drop(before_file);
    let before_number = number_of(&before);
    let out = super::ShellTool::new(shell)
        .execute(serde_json::json!({"command": command}), &c)
        .await
        .unwrap();
    assert!(out.contains("full output"), "the run must spill: {out}");
    let spool = c
        .spooled_output_for(command)
        .expect("the spill was recorded under the command's base");
    let (after, after_file) = crate::create_overflow_file(&spill_dir, "shell").unwrap();
    drop(after_file);
    let after_number = number_of(&after);
    let name = spool.file_name().unwrap().to_str().unwrap();
    let digits = name
        .strip_prefix("shell-")
        .and_then(|rest| rest.strip_suffix(".txt"))
        .unwrap_or_else(|| panic!("expected shell-<n>.txt, got {name}"));
    assert!(!digits.is_empty(), "missing counter: {name}");
    assert!(
        digits.bytes().all(|b| b.is_ascii_digit()),
        "name must be shell-<decimal>.txt (no stamp or extra fields): {name}"
    );
    let shell_number = number_of(&spool);
    assert!(
        before_number < shell_number && shell_number < after_number,
        "the shell's number ({shell_number}) must come from the shared counter between {before_number} and {after_number}"
    );
    assert!(
        out.contains(&crate::display_path(&spool, c.unix_style_paths)),
        "the pointer must name the spilled path: {out}"
    );
    let _ = std::fs::remove_file(&before);
    let _ = std::fs::remove_file(&after);
    let _ = std::fs::remove_file(&spool);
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
                .expect("a guardrail ask waits for its reply")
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
            .expect("a guardrail ask waits for its reply")
            .send(crate::AskReply::Chosen {
                option: 1,
                text: "Deny".into(),
            })
            .unwrap();

        // 2. Cancelled (Esc)
        let req = rx.recv().await.expect("cancel prompt");
        req.reply
            .expect("a guardrail ask waits for its reply")
            .send(crate::AskReply::Cancelled)
            .unwrap();

        // 3. ChatAboutIt
        let req = rx.recv().await.expect("chat prompt");
        req.reply
            .expect("a guardrail ask waits for its reply")
            .send(crate::AskReply::ChatAboutIt)
            .unwrap();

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

/// A session narrowed with `no_background` refuses detached shell calls and
/// still runs foreground ones.
#[tokio::test]
async fn narrowing_no_background_refuses_detached_shell_and_allows_foreground() {
    let Some(shell) = Shell::detect() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = crate::ToolContext::new(dir.path());
    ctx.narrowing.no_background = true;
    let tool = ShellTool::new(shell);

    let err = tool
        .execute(
            json!({
                "command": "echo bg",
                "description": "background echo",
                "background": true,
            }),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("background commands are disabled"), "{err}");

    let out = tool
        .execute(
            json!({ "command": "echo fg", "description": "foreground echo" }),
            &ctx,
        )
        .await
        .expect("foreground shell still runs");
    assert!(out.contains("fg"), "{out}");
}

/// A session narrowed with `no_watches` refuses watch-typed background calls
/// and repeats before any command starts.
#[tokio::test]
async fn narrowing_no_watches_refuses_watch_and_repeat() {
    let Some(shell) = Shell::detect() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = crate::ToolContext::new(dir.path());
    ctx.narrowing.no_watches = true;
    let tool = ShellTool::new(shell);

    for args in [
        json!({
            "command": "echo watch",
            "description": "watch echo",
            "background": true,
            "type": "watch",
        }),
        json!({
            "command": "echo watch",
            "description": "watch echo",
            "background": true,
            "type": "watch",
            "repeat": true,
        }),
    ] {
        let err = tool
            .execute(args.clone(), &ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("background watches are disabled"), "{err}");
    }
}
