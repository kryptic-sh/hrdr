//! User-configured shell hooks, in two families:
//!
//! * **File hooks** ([`Hook`], [`run_file_hooks`]) — run after `edit`/`write`
//!   mutate a matching file. Formatters, mostly (`cargo fmt`,
//!   `prettier --write`). Like the guardrails, a config rule the model can't
//!   forget — but hooks are operator-configured and intentionally bypass the
//!   command guardrails. The mutating tool re-reads the file *after* hooks
//!   run, so the diff the model sees (and the text its next `old_string`
//!   must match) is the post-hook content.
//! * **Lifecycle hooks** ([`EventHook`], [`run_event_hooks`]) — run on agent
//!   events (`pre_tool`, `post_tool`, `user_prompt`, `turn_end`,
//!   `session_start`, `session_end`). Each hook gets one JSON object on
//!   stdin describing the event. Exit 0 proceeds (stdout of a `user_prompt`
//!   hook is injected as context); **exit 2 blocks** the tool call / prompt
//!   with the hook's stderr as the reason. Blocking events (`pre_tool`,
//!   `user_prompt`) fail closed — timeouts, spawn failures, and other non-zero
//!   exits also block the action with an error instead of letting it through.
//!   Non-blocking events (`post_tool`, `turn_end`, `session_start`,
//!   `session_end`) fail open with a warning note.

use std::path::Path;
use std::time::Duration;

use crate::Shell;

/// One configured hook: run `run` (with `{path}` substituted) after tool `on`
/// successfully mutates a file matching `glob`.
#[derive(Debug, Clone)]
pub struct Hook {
    /// Tool that triggers it: `edit` or `write` (`*` for both).
    pub on: String,
    /// File filter, matched against the file name and the cwd-relative path;
    /// `None` matches everything.
    pub glob: Option<glob::Pattern>,
    /// Shell command template; every `{path}` becomes the (quoted) file path.
    pub run: String,
    /// Kill the hook after this long (default [`DEFAULT_HOOK_TIMEOUT_SECS`]).
    pub timeout_secs: u64,
}

/// Default per-hook timeout: formatters are fast; anything slower is stuck.
pub const DEFAULT_HOOK_TIMEOUT_SECS: u64 = 30;

impl Hook {
    /// Whether this hook applies to `tool` mutating `path` (relative to `cwd`).
    fn matches(&self, tool: &str, path: &Path, cwd: &Path) -> bool {
        if self.on != "*" && self.on != tool {
            return false;
        }
        let Some(pat) = &self.glob else {
            return true;
        };
        let name_hit = path
            .file_name()
            .map(|n| pat.matches(&n.to_string_lossy()))
            .unwrap_or(false);
        let rel = path.strip_prefix(cwd).unwrap_or(path);
        name_hit || pat.matches_path(rel)
    }
}

/// Substitute `{path}` with the file path quoted for `shell`.
///
/// The quoting is the shell's own (see [`Shell::quote`]) — hooks run through the
/// same interpreter the `shell` tool resolves, so they must quote the same way.
fn render_command(template: &str, path: &Path, shell: Shell) -> String {
    let quoted = shell.quote(&path.display().to_string());
    template.replace("{path}", &quoted)
}

/// Run every hook matching (`tool`, `path`) sequentially, returning one
/// warning line per hook that failed or timed out (empty = all quiet).
/// Success output is discarded — the caller re-reads the file and diffs, so
/// the model sees the effect, not the chatter.
pub async fn run_file_hooks(hooks: &[Hook], tool: &str, path: &Path, cwd: &Path) -> Vec<String> {
    let mut notes = Vec::new();
    let matching: Vec<&Hook> = hooks
        .iter()
        .filter(|h| h.matches(tool, path, cwd))
        .collect();
    // Resolve the shell once, and only when a hook actually matched — reported
    // once rather than per hook, and never on the common no-hooks path.
    if matching.is_empty() {
        return notes;
    }
    let Some(shell) = Shell::detect() else {
        notes.push(
            "file hooks skipped: no shell (bash or sh) on PATH to run them — on Windows, \
             use WSL or Git Bash"
                .to_string(),
        );
        return notes;
    };
    for hook in matching {
        let cmd_line = render_command(&hook.run, path, shell);
        let mut cmd = shell.command(&cmd_line);
        cmd.current_dir(cwd);
        // A file hook (a formatter, mostly) never reads stdin; leaving it
        // inherited would let it block on the TUI's terminal. Null it — the
        // lifecycle hooks below deliberately pipe stdin to feed their payload.
        // Pipe stdout/stderr: `wait_with_output()` only captures piped streams,
        // and inherited ones would print onto the TUI's alternate screen and
        // leave the failure `detail` empty. (`Command::output()`, which this
        // spawn replaced, set these implicitly.)
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        cmd.kill_on_drop(true);
        let timeout = Duration::from_secs(hook.timeout_secs);
        notes.extend(hook_notes(
            &hook.run,
            hook.timeout_secs,
            run_hook(&mut cmd, timeout, None).await,
        ));
    }
    notes
}

/// The three ways a hook run can end, reduced to what the two hook families
/// share: completed (any status — the caller decides what a success means:
/// the file path discards output, the lifecycle path takes stdout as context
/// and treats exit 2 as a block), failed to spawn, or killed by the timer.
enum HookRun {
    /// Ran to completion, `Output` in hand.
    Done(std::process::Output),
    /// Failed to spawn.
    CouldntRun(std::io::Error),
    /// Killed by the timer.
    TimedOut,
}

/// Spawn `cmd` as a process group, feed `stdin` if given, race it against
/// `timeout`, and classify the run. When the timer wins the whole tree is
/// killed (a hook that shelled out to something goes with it); a run that
/// completed successfully releases the group guard so a deliberately
/// backgrounded descendant survives — failure and timeout keep the armed
/// guard, whose drop-kill is the backstop there. Group setup is best-effort:
/// a hook whose group couldn't be set up still runs.
async fn run_hook(
    cmd: &mut tokio::process::Command,
    timeout: Duration,
    stdin: Option<&[u8]>,
) -> HookRun {
    match crate::proc::spawn_group_best_effort(cmd) {
        Ok((mut child, mut group)) => {
            let ran = tokio::time::timeout(timeout, async {
                if let Some(data) = stdin
                    && let Some(mut stdin) = child.stdin.take()
                {
                    use tokio::io::AsyncWriteExt;
                    // A hook that never reads stdin is fine — the write
                    // fails when the pipe closes and we move on to
                    // waiting.
                    let _ = stdin.write_all(data).await;
                }
                child.wait_with_output().await
            })
            .await;
            if ran.is_err() {
                group.kill();
            }
            if let Ok(Ok(o)) = &ran
                && o.status.success()
            {
                group.release();
            }
            match ran {
                Ok(Ok(out)) => HookRun::Done(out),
                Ok(Err(e)) => HookRun::CouldntRun(e),
                Err(_) => HookRun::TimedOut,
            }
        }
        Err(e) => HookRun::CouldntRun(e),
    }
}

/// Recovery hint appended to fail-closed blocking hook errors so the user
/// knows how to recover when a `pre_tool` or `user_prompt` hook is broken.
const HOOK_RECOVERY_HINT: &str = "fix or remove the hook in config.toml and restart";

fn hook_output_detail(o: &std::process::Output) -> String {
    let mut detail = String::from_utf8_lossy(&o.stderr).trim().to_string();
    if detail.is_empty() {
        detail = String::from_utf8_lossy(&o.stdout).trim().to_string();
    }
    crate::truncate_inline(&detail, 300)
}

/// The notes one failed hook produces — the same three strings in both hook
/// families: a nonzero exit (stderr, or stdout when stderr is empty, inline-
/// truncated), a spawn failure, or a timeout. Empty when the run succeeded.
fn hook_notes(run: &str, timeout_secs: u64, ran: HookRun) -> Vec<String> {
    match ran {
        HookRun::Done(o) if o.status.success() => Vec::new(),
        HookRun::Done(o) => {
            let detail = hook_output_detail(&o);
            vec![format!(
                "[hook `{run}` failed ({}){}]",
                o.status,
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                }
            )]
        }
        HookRun::CouldntRun(e) => vec![format!("[hook `{run}` couldn't run: {e}]")],
        HookRun::TimedOut => vec![format!(
            "[hook `{run}` timed out after {timeout_secs}s; killed]"
        )],
    }
}

/// Error message when a blocking lifecycle hook (`pre_tool`, `user_prompt`)
/// fails to produce a clean allow/veto verdict (fail-closed).
fn blocking_failure_reason(run: &str, timeout_secs: u64, ran: HookRun) -> String {
    let reason = match ran {
        HookRun::Done(o) => {
            let detail = hook_output_detail(&o);
            if detail.is_empty() {
                format!("hook `{run}` failed ({}) ({HOOK_RECOVERY_HINT})", o.status)
            } else {
                format!(
                    "hook `{run}` failed ({}): {detail} ({HOOK_RECOVERY_HINT})",
                    o.status
                )
            }
        }
        HookRun::CouldntRun(e) => {
            format!("hook `{run}` could not run: {e} ({HOOK_RECOVERY_HINT})")
        }
        HookRun::TimedOut => {
            format!(
                "hook `{run}` timed out after {timeout_secs}s and was killed ({HOOK_RECOVERY_HINT})"
            )
        }
    };
    crate::truncate_inline(&reason, 2_000)
}

// ── Lifecycle hooks ─────────────────────────────────────────────────────────

/// The agent events a lifecycle hook can attach to (config `event = "…"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookEvent {
    /// Before a tool call executes. Exit 2 vetoes the call; timeouts, spawn
    /// failures, and non-zero crashes also fail closed and block the call.
    PreTool,
    /// After a tool call finishes (its result is in the payload).
    PostTool,
    /// When a user message is submitted, before the turn starts. Exit 2
    /// vetoes the message; timeouts, spawn failures, and non-zero crashes also
    /// fail closed and block the message; stdout on exit 0 is injected as
    /// extra context for the model.
    UserPrompt,
    /// After a turn completes.
    TurnEnd,
    /// When a session opens.
    SessionStart,
    /// When a session ends (app quit).
    SessionEnd,
}

impl HookEvent {
    /// Parse a config `event` string. `None` for an unknown name (skipped,
    /// lenient like the rest of config parsing).
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "pre_tool" => Self::PreTool,
            "post_tool" => Self::PostTool,
            "user_prompt" => Self::UserPrompt,
            "turn_end" => Self::TurnEnd,
            "session_start" => Self::SessionStart,
            "session_end" => Self::SessionEnd,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreTool => "pre_tool",
            Self::PostTool => "post_tool",
            Self::UserPrompt => "user_prompt",
            Self::TurnEnd => "turn_end",
            Self::SessionStart => "session_start",
            Self::SessionEnd => "session_end",
        }
    }

    /// Whether this event can block the agent action (`pre_tool` and
    /// `user_prompt`). Blocking events fail closed on timeout, spawn failure,
    /// missing shell, or non-zero crash.
    pub fn can_block(self) -> bool {
        matches!(self, Self::PreTool | Self::UserPrompt)
    }
}

/// One configured lifecycle hook: run `run` when `event` fires (for the tool
/// events, only when the tool's name matches `on`; `*` matches every tool).
#[derive(Debug, Clone)]
pub struct EventHook {
    pub event: HookEvent,
    /// Tool-name filter for `pre_tool`/`post_tool` (`*` = any tool). Ignored
    /// by the non-tool events.
    pub on: String,
    /// Shell command; receives the event payload as JSON on stdin, plus
    /// `HRDR_HOOK_EVENT` / `HRDR_HOOK_TOOL` in the environment.
    pub run: String,
    /// Kill the hook after this long (default [`DEFAULT_HOOK_TIMEOUT_SECS`]).
    pub timeout_secs: u64,
}

/// What a round of lifecycle hooks decided.
#[derive(Debug, Default)]
pub struct HookOutcome {
    /// `Some(reason)` when a hook blocked the tool call / prompt — either via
    /// explicit exit 2, or (for blocking events `pre_tool` and `user_prompt`)
    /// when a hook timed out, could not spawn, or crashed with another
    /// non-zero status (fail-closed). The first blocking hook wins; later
    /// hooks don't run.
    pub block: Option<String>,
    /// One warning per non-blocking hook that failed (nonzero exit other than
    /// 2, couldn't spawn, or timed out) — surfaced to the model/user.
    pub notes: Vec<String>,
    /// Successful hooks' stdout (trimmed, non-empty only) — `user_prompt`
    /// hooks inject these as context for the model.
    pub context: Vec<String>,
}

/// Run every hook registered for `event` (and matching `tool`, for the tool
/// events) sequentially, feeding each `payload` as JSON on stdin.
pub async fn run_event_hooks(
    hooks: &[EventHook],
    event: HookEvent,
    tool: Option<&str>,
    payload: &serde_json::Value,
    cwd: &Path,
) -> HookOutcome {
    let mut out = HookOutcome::default();
    let matches = |h: &EventHook| {
        h.event == event
            && match tool {
                Some(t) => h.on == "*" || h.on == t,
                None => true,
            }
    };
    // As in `run_file_hooks`: one shell, resolved only once a hook matched.
    if !hooks.iter().any(matches) {
        return out;
    }
    let matching = hooks.iter().filter(|h| matches(h));
    let Some(shell) = Shell::detect() else {
        let msg = "no shell (bash or sh) on PATH to run lifecycle hooks — on Windows, \
                   use WSL or Git Bash";
        if event.can_block() {
            out.block = Some(format!("{msg} ({HOOK_RECOVERY_HINT})"));
        } else {
            out.notes.push(format!("lifecycle hooks skipped: {msg}"));
        }
        return out;
    };
    let payload = payload.to_string();
    for hook in matching {
        let mut cmd = shell.command(&hook.run);
        cmd.current_dir(cwd)
            .env("HRDR_HOOK_EVENT", event.as_str())
            .env("HRDR_HOOK_TOOL", tool.unwrap_or(""))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let timeout = Duration::from_secs(hook.timeout_secs);
        match run_hook(&mut cmd, timeout, Some(payload.as_bytes())).await {
            HookRun::Done(o) if o.status.success() => {
                let stdout = String::from_utf8_lossy(&o.stdout).trim().to_string();
                if !stdout.is_empty() {
                    out.context.push(crate::truncate_inline(&stdout, 10_000));
                }
            }
            HookRun::Done(o) if o.status.code() == Some(2) => {
                let mut reason = String::from_utf8_lossy(&o.stderr).trim().to_string();
                if reason.is_empty() {
                    reason = String::from_utf8_lossy(&o.stdout).trim().to_string();
                }
                if reason.is_empty() {
                    reason = format!("hook `{}` exited 2", hook.run);
                }
                out.block = Some(crate::truncate_inline(&reason, 2_000));
                break;
            }
            ran if event.can_block() => {
                out.block = Some(blocking_failure_reason(&hook.run, hook.timeout_secs, ran));
                break;
            }
            ran => out
                .notes
                .extend(hook_notes(&hook.run, hook.timeout_secs, ran)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hook(on: &str, glob: Option<&str>, run: &str) -> Hook {
        Hook {
            on: on.to_string(),
            glob: glob.map(|g| glob::Pattern::new(g).unwrap()),
            run: run.to_string(),
            timeout_secs: DEFAULT_HOOK_TIMEOUT_SECS,
        }
    }

    #[test]
    fn matching_by_tool_and_glob() {
        let cwd = Path::new("/proj");
        let h = hook("edit", Some("*.rs"), "true");
        assert!(h.matches("edit", Path::new("/proj/src/main.rs"), cwd));
        assert!(!h.matches("write", Path::new("/proj/src/main.rs"), cwd));
        assert!(!h.matches("edit", Path::new("/proj/README.md"), cwd));
        // `*` tool matches both; no glob matches every file.
        let any = hook("*", None, "true");
        assert!(any.matches("edit", Path::new("/proj/x"), cwd));
        assert!(any.matches("write", Path::new("/proj/x"), cwd));
        // Path-shaped globs match against the cwd-relative path.
        let nested = hook("edit", Some("src/**/*.rs"), "true");
        assert!(nested.matches("edit", Path::new("/proj/src/a/b.rs"), cwd));
        assert!(!nested.matches("edit", Path::new("/proj/tests/a.rs"), cwd));
    }

    #[test]
    fn command_rendering_quotes_path() {
        let cmd = render_command(
            "fmt {path} && check {path}",
            Path::new("/tmp/a b.rs"),
            Shell::Bash,
        );
        // POSIX quoting on every platform — hooks always run through bash/sh.
        assert_eq!(cmd, "fmt '/tmp/a b.rs' && check '/tmp/a b.rs'");
    }

    /// Single quotes make the path inert: an embedded quote is escaped, and the
    /// characters that would have been live under `cmd.exe` (`%VAR%` expansion,
    /// `^` escaping) are just literal bytes inside the quotes.
    #[test]
    fn command_rendering_neutralizes_shell_metacharacters() {
        let cmd = render_command("fmt {path}", Path::new("/tmp/a %PATH% ^ b.rs"), Shell::Bash);
        assert_eq!(cmd, "fmt '/tmp/a %PATH% ^ b.rs'");

        // `'` -> `'\''`: close the quote, escaped literal quote, reopen.
        let cmd = render_command("fmt {path}", Path::new("/tmp/it's.rs"), Shell::Bash);
        assert_eq!(cmd, r"fmt '/tmp/it'\''s.rs'");

        // A path that tries to close the quote and append a command stays one
        // argument — the injected `;` and `rm` are inside the quotes.
        let cmd = render_command(
            "fmt {path}",
            Path::new("/tmp/a'; rm -rf /; '.rs"),
            Shell::Bash,
        );
        assert_eq!(cmd, r"fmt '/tmp/a'\''; rm -rf /; '\''.rs'");
    }

    fn hook_append_y(shell: Shell) -> &'static str {
        match shell {
            Shell::Bash | Shell::Posix => "printf y >> {path}",
            Shell::PowerShell => "Add-Content -LiteralPath {path} -NoNewline -Value y",
        }
    }

    fn stderr_exit(shell: Shell, message: &str, code: u8) -> String {
        match shell {
            Shell::Bash | Shell::Posix => format!("echo {message} >&2; exit {code}"),
            Shell::PowerShell => format!("[Console]::Error.WriteLine('{message}'); exit {code}"),
        }
    }

    fn sleep_cmd(shell: Shell, secs: u64) -> String {
        match shell {
            Shell::Bash | Shell::Posix => format!("sleep {secs}"),
            Shell::PowerShell => format!("Start-Sleep -Seconds {secs}"),
        }
    }

    fn event_stdout(shell: Shell, text: &str) -> String {
        match shell {
            Shell::Bash | Shell::Posix => format!("cat > /dev/null; echo {text}"),
            Shell::PowerShell => {
                format!("$null = [Console]::In.ReadToEnd(); Write-Output '{text}'")
            }
        }
    }

    fn event_payload_probe(shell: Shell) -> &'static str {
        match shell {
            Shell::Bash | Shell::Posix => "grep -o pre_tool",
            Shell::PowerShell => {
                "$payload = [Console]::In.ReadToEnd(); if ($payload -match 'pre_tool') { 'pre_tool' }"
            }
        }
    }

    #[tokio::test]
    async fn hooks_run_fail_and_time_out() {
        if crate::test_env::shell().is_none() {
            return;
        }
        let shell = crate::test_env::shell().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f.txt");
        std::fs::write(&file, "x").unwrap();
        // A hook that mutates the file runs quietly…
        let ok = hook("edit", None, hook_append_y(shell));
        let notes = run_file_hooks(&[ok], "edit", &file, dir.path()).await;
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "xy");
        // …a failing hook reports, with its stderr…
        let bad = hook("edit", None, &stderr_exit(shell, "broken", 3));
        let notes = run_file_hooks(&[bad], "edit", &file, dir.path()).await;
        assert_eq!(notes.len(), 1);
        assert!(
            notes[0].contains("failed") && notes[0].contains("broken"),
            "{}",
            notes[0]
        );
        // …and a hung hook is killed at its timeout. One second, not the old
        // `100` — that was 100 *milliseconds* when this field was `timeout_ms`,
        // and reading it as seconds would make this test wait a minute and a half
        // for a `sleep 5` that the timeout is supposed to cut short.
        let mut slow = hook("edit", None, &sleep_cmd(shell, 5));
        slow.timeout_secs = 1;
        let notes = run_file_hooks(&[slow], "edit", &file, dir.path()).await;
        assert_eq!(notes.len(), 1);
        // The whole number, with its unit: the note said `1ms` for a full
        // second once, because the format string outlived the field rename.
        assert!(
            notes[0].contains("timed out after 1s"),
            "the timeout note must carry the field's real unit: {}",
            notes[0]
        );
    }

    fn event_hook(event: HookEvent, on: &str, run: &str) -> EventHook {
        EventHook {
            event,
            on: on.to_string(),
            run: run.to_string(),
            timeout_secs: DEFAULT_HOOK_TIMEOUT_SECS,
        }
    }

    #[test]
    fn event_names_round_trip() {
        for name in [
            "pre_tool",
            "post_tool",
            "user_prompt",
            "turn_end",
            "session_start",
            "session_end",
        ] {
            assert_eq!(HookEvent::parse(name).unwrap().as_str(), name);
        }
        assert!(HookEvent::parse("no_such_event").is_none());
        assert!(
            HookEvent::parse("file").is_none(),
            "file hooks aren't events"
        );
    }

    /// The whole contract in one pass: matching by event + tool, the JSON
    /// payload on stdin, exit 2 blocking with stderr as the reason (and
    /// stopping later hooks), other failures becoming notes, and stdout of a
    /// clean hook landing in `context`.
    #[tokio::test]
    async fn event_hooks_block_note_and_inject() {
        if crate::test_env::shell().is_none() {
            return;
        }
        let shell = crate::test_env::shell().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let payload = serde_json::json!({"event": "pre_tool", "tool": "bash"});

        // Only hooks for this event + tool run.
        let hooks = vec![
            event_hook(HookEvent::PostTool, "*", &stderr_exit(shell, "unused", 2)), // wrong event
            event_hook(HookEvent::PreTool, "edit", &stderr_exit(shell, "unused", 2)), // wrong tool
            event_hook(HookEvent::PreTool, "bash", &event_stdout(shell, "saw-it")),
        ];
        let out = run_event_hooks(
            &hooks,
            HookEvent::PreTool,
            Some("bash"),
            &payload,
            dir.path(),
        )
        .await;
        assert!(out.block.is_none());
        assert!(out.notes.is_empty(), "{:?}", out.notes);
        assert_eq!(out.context, vec!["saw-it".to_string()]);

        // The payload arrives on stdin.
        let hooks = vec![event_hook(
            HookEvent::PreTool,
            "*",
            event_payload_probe(shell),
        )];
        let out = run_event_hooks(
            &hooks,
            HookEvent::PreTool,
            Some("bash"),
            &payload,
            dir.path(),
        )
        .await;
        assert_eq!(out.context, vec!["pre_tool".to_string()]);

        // Exit 2 blocks with stderr as the reason and stops the chain.
        let hooks = vec![
            event_hook(HookEvent::PreTool, "*", &stderr_exit(shell, "nope", 2)),
            event_hook(HookEvent::PreTool, "*", &event_stdout(shell, "never-runs")),
        ];
        let out = run_event_hooks(
            &hooks,
            HookEvent::PreTool,
            Some("bash"),
            &payload,
            dir.path(),
        )
        .await;
        assert_eq!(out.block.as_deref(), Some("nope"));
        assert!(out.context.is_empty(), "the chain stopped at the block");

        // Any other failure is a non-blocking note.
        let hooks = vec![event_hook(
            HookEvent::TurnEnd,
            "*",
            &stderr_exit(shell, "broken", 1),
        )];
        let out = run_event_hooks(&hooks, HookEvent::TurnEnd, None, &payload, dir.path()).await;
        assert!(out.block.is_none());
        assert_eq!(out.notes.len(), 1);
        assert!(out.notes[0].contains("broken"), "{}", out.notes[0]);

        // A hung hook is killed at its timeout and reports it in seconds — the
        // unit the field is actually in. One second, not the old `100`: that
        // was 100 *milliseconds* back when the field was `timeout_ms`, and
        // reading it as seconds would make this wait a minute and a half.
        let mut slow = event_hook(HookEvent::TurnEnd, "*", &sleep_cmd(shell, 5));
        slow.timeout_secs = 1;
        let out = run_event_hooks(&[slow], HookEvent::TurnEnd, None, &payload, dir.path()).await;
        assert!(out.block.is_none());
        assert_eq!(out.notes.len(), 1);
        assert!(
            out.notes[0].contains("timed out after 1s"),
            "the timeout note must carry the field's real unit: {}",
            out.notes[0]
        );
    }

    #[test]
    fn blocking_event_classification_matches_pre_tool_and_user_prompt() {
        assert!(HookEvent::PreTool.can_block());
        assert!(HookEvent::UserPrompt.can_block());
        assert!(!HookEvent::PostTool.can_block());
        assert!(!HookEvent::TurnEnd.can_block());
        assert!(!HookEvent::SessionStart.can_block());
        assert!(!HookEvent::SessionEnd.can_block());
    }

    /// Blocking lifecycle hooks (`pre_tool` and `user_prompt`) fail closed on
    /// non-zero crash, timeout, and spawn failure — setting `block` with a
    /// clear error and recovery hint and stopping the rest of the chain.
    #[tokio::test]
    async fn blocking_hooks_fail_closed_on_crash_timeout_and_spawn_failure() {
        if crate::test_env::shell().is_none() {
            return;
        }
        let shell = crate::test_env::shell().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let missing_cwd = dir.path().join("does-not-exist");

        for (event, tool) in [
            (HookEvent::PreTool, Some("bash")),
            (HookEvent::UserPrompt, None),
        ] {
            let payload = serde_json::json!({"event": event.as_str()});

            // Non-zero crash (exit 1) blocks with stderr detail and stops the chain.
            let hooks = vec![
                event_hook(event, "*", &stderr_exit(shell, "boom", 1)),
                event_hook(event, "*", &event_stdout(shell, "never-runs")),
            ];
            let out = run_event_hooks(&hooks, event, tool, &payload, dir.path()).await;
            let block = out
                .block
                .as_deref()
                .expect("crash on blocking hook must fail closed");
            assert!(
                block.contains("failed") && block.contains("boom") && block.contains("config.toml"),
                "{block}"
            );
            assert!(out.notes.is_empty(), "{:?}", out.notes);
            assert!(out.context.is_empty(), "the chain stopped at the block");

            // Timeout blocks with the timeout duration and stops the chain.
            let mut slow = event_hook(event, "*", &sleep_cmd(shell, 5));
            slow.timeout_secs = 1;
            let hooks = vec![
                slow,
                event_hook(event, "*", &event_stdout(shell, "never-runs")),
            ];
            let out = run_event_hooks(&hooks, event, tool, &payload, dir.path()).await;
            let block = out
                .block
                .as_deref()
                .expect("timeout on blocking hook must fail closed");
            assert!(
                block.contains("timed out after 1s") && block.contains("config.toml"),
                "{block}"
            );
            assert!(out.notes.is_empty(), "{:?}", out.notes);
            assert!(out.context.is_empty(), "the chain stopped at the block");

            // Spawn failure (invalid cwd) blocks with the I/O error and stops the chain.
            let hooks = vec![
                event_hook(event, "*", &event_stdout(shell, "ok")),
                event_hook(event, "*", &event_stdout(shell, "never-runs")),
            ];
            let out = run_event_hooks(&hooks, event, tool, &payload, &missing_cwd).await;
            let block = out
                .block
                .as_deref()
                .expect("spawn failure on blocking hook must fail closed");
            assert!(
                block.contains("could not run") && block.contains("config.toml"),
                "{block}"
            );
            assert!(out.notes.is_empty(), "{:?}", out.notes);
            assert!(out.context.is_empty(), "the chain stopped at the block");
        }
    }

    /// Non-blocking lifecycle hooks (`post_tool`, etc.) keep their fail-open
    /// behavior: failures become notes and subsequent hooks still run.
    #[tokio::test]
    async fn non_blocking_hooks_still_fail_open_with_notes() {
        if crate::test_env::shell().is_none() {
            return;
        }
        let shell = crate::test_env::shell().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let payload = serde_json::json!({"event": "post_tool", "tool": "bash"});

        let hooks = vec![
            event_hook(HookEvent::PostTool, "*", &stderr_exit(shell, "lint-err", 1)),
            event_hook(HookEvent::PostTool, "*", &event_stdout(shell, "still-runs")),
        ];
        let out = run_event_hooks(
            &hooks,
            HookEvent::PostTool,
            Some("bash"),
            &payload,
            dir.path(),
        )
        .await;
        assert!(out.block.is_none(), "post_tool must fail open");
        assert_eq!(out.notes.len(), 1);
        assert!(out.notes[0].contains("lint-err"), "{}", out.notes[0]);
        assert_eq!(out.context, vec!["still-runs".to_string()]);

        // Spawn failure on a non-blocking event also fails open with a note.
        let missing_cwd = dir.path().join("does-not-exist");
        let hooks = vec![event_hook(
            HookEvent::PostTool,
            "*",
            &event_stdout(shell, "ok"),
        )];
        let out = run_event_hooks(
            &hooks,
            HookEvent::PostTool,
            Some("bash"),
            &payload,
            &missing_cwd,
        )
        .await;
        assert!(
            out.block.is_none(),
            "post_tool spawn failure must fail open"
        );
        assert_eq!(out.notes.len(), 1);
        assert!(out.notes[0].contains("couldn't run"), "{}", out.notes[0]);
    }
}
