//! Does a `shell` command print a non-zero exit status (`echo $?`,
//! `echo "exit=$?"`, PowerShell's `$LASTEXITCODE`)?
//!
//! A hint for the failing-result reminder, not a shell parser: each
//! `echo`/`printf`/`Write-Output`/`Write-Host` segment whose argument text
//! carries a live status token (not after a backslash, not inside single
//! quotes) contributes the text before the token as its prefix and the text
//! after it as its suffix, and an output line matches when the whole line is
//! `prefix<digits>suffix` (trailing blanks aside). Echoes sharing a prefix,
//! suffix and status token keep their last n values and pair them in order; any
//! echo whose value is a failure makes the command one, and a `$?` line above
//! 255 is ignored.
//! Not recognised on purpose: `rc=$?; echo $rc`, `printf` conversions, an echo
//! inside `sh -c '...'`, a redirect after the text (`echo $? >f`), and a
//! leading `\n` (`echo -e '\nexit=$?'`).

use super::run::{
    GREP_PROGRAMS,
    program_name,
};
use crate::guardrails::{
    segment_program,
    split_command_segments,
};

struct Echo {
    prefix: String,
    suffix: String,
    /// One entry per echo in command order: the command right before it treats
    /// exit 1 as "no match" or false.
    one_is_no_match: Vec<bool>,
    /// Whether it prints `$?` (at most 255) rather than `$LASTEXITCODE`.
    question: bool,
    /// The last values matched on output lines, at most one per echo.
    values: Vec<i32>,
}

/// The echoed statuses parsed from a command, matched against output lines.
pub(super) struct EchoedStatus(Vec<Echo>);

impl EchoedStatus {
    /// Parse every echo segment of `command` for a live status token.
    pub(super) fn for_command(command: &str) -> Self {
        // `2>&1` and `&>file` must not split the preceding command away at the
        // `&`. The guardrail splitter itself stays as it is; only this copy is
        // normalised so the echo still sees the command before it.
        let command = command.replace("&>", ">").replace(">&", ">");
        let mut echoes = Vec::new();
        let mut previous: Option<String> = None;
        for segment in split_command_segments(&command) {
            let Some(program) = segment_program(&segment) else {
                continue;
            };
            if matches!(
                program_name(&program).to_ascii_lowercase().as_str(),
                "echo" | "printf" | "write-output" | "write-host"
            ) {
                let one_is_no_match = previous
                    .as_deref()
                    .and_then(segment_program)
                    .is_some_and(|p| is_no_match_program(&p));
                collect_echoes(&segment, &program, one_is_no_match, &mut echoes);
            }
            previous = Some(segment);
        }
        Self(echoes)
    }

    /// Match one output line against every echo, keeping each echo's last value.
    pub(super) fn observe(&mut self, line: &str) {
        let line = line.trim_end();
        for echo in &mut self.0 {
            if let Some(value) = echo.value_on(line) {
                if echo.question && value > 255 {
                    continue;
                }
                if echo.values.len() == echo.one_is_no_match.len() {
                    echo.values.remove(0);
                }
                echo.values.push(value);
            }
        }
    }

    /// Whether any echo's last matched status is a failure.
    pub(super) fn failed(&self) -> bool {
        self.0.iter().any(Echo::failed)
    }
}

/// `grep`/`rg` exit 1 for "no match" and `diff`/`cmp`/`test`/`[`/`[[` for
/// "no" — not a failed command.
fn is_no_match_program(program: &str) -> bool {
    let name = program_name(program).to_ascii_lowercase();
    GREP_PROGRAMS.contains(&name.as_str())
        || matches!(name.as_str(), "diff" | "cmp" | "test" | "[" | "[[")
}

impl Echo {
    /// The value this echo would print for `line`, when the whole line is its
    /// prefix, digits and suffix.
    fn value_on(&self, line: &str) -> Option<i32> {
        let rest = line.strip_prefix(&self.prefix)?;
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let after = &rest[digits..];
        if after.trim_end() != self.suffix.trim_end() {
            return None;
        }
        rest[..digits].parse().ok()
    }

    /// Whether any echo's paired value is a failure.
    fn failed(&self) -> bool {
        self.values
            .iter()
            .zip(&self.one_is_no_match)
            .any(|(&value, &one_is_no_match)| value != 0 && !(value == 1 && one_is_no_match))
    }
}

/// The text after `program` in `segment`, or `None` when it is not a word there.
fn after_program<'a>(segment: &'a str, program: &str) -> Option<&'a str> {
    let mut offset = 0;
    let mut rest = segment;
    while !rest.is_empty() {
        let trimmed = rest.trim_start();
        offset += rest.len() - trimmed.len();
        let end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
        if &trimmed[..end] == program {
            return Some(&segment[offset + end..]);
        }
        offset += end;
        rest = &trimmed[end..];
    }
    None
}

/// Length of a live `$?` or `$LASTEXITCODE` starting at byte `at`.
fn status_len(text: &str, at: usize) -> Option<usize> {
    const NAME: &str = "$LASTEXITCODE";
    let rest = &text[at..];
    if rest.starts_with("$?") {
        return Some(2);
    }
    let head = rest.get(..NAME.len())?;
    if !head.eq_ignore_ascii_case(NAME) {
        return None;
    }
    let next = rest[NAME.len()..].chars().next();
    if next.is_some_and(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    Some(NAME.len())
}

/// Collect the one live status echo in an `echo`/`printf`/`Write-*` segment.
fn collect_echoes(segment: &str, program: &str, one_is_no_match: bool, out: &mut Vec<Echo>) {
    let Some(mut args) = after_program(segment, program).map(str::trim_start) else {
        return;
    };
    // `echo`'s leading option words (`-n`, `-e`, `-E`, combined) are not text.
    if program_name(program).eq_ignore_ascii_case("echo") {
        while let Some(rest) = args.strip_prefix('-') {
            let word_len: usize = rest
                .chars()
                .take_while(|c| matches!(c, 'n' | 'e' | 'E'))
                .map(char::len_utf8)
                .sum();
            if word_len == 0 {
                break;
            }
            let after = &rest[word_len..];
            if after.chars().next().is_some_and(|c| !c.is_whitespace()) {
                break;
            }
            args = after.trim_start();
        }
    }
    // Drop the quotes, and find the first live status token: one after a
    // backslash or inside single quotes is literal, not the shell's status.
    let mut text = String::new();
    let mut token: Option<(usize, usize, bool)> = None;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut rest = args;
    while let Some(c) = rest.chars().next() {
        let c_len = c.len_utf8();
        if c == '\\' && !in_single {
            // `\\` prints one backslash and is not an escape for what follows.
            if escaped {
                escaped = false;
            } else {
                text.push(c);
                escaped = true;
            }
            rest = &rest[c_len..];
            continue;
        }
        if !escaped && c == '\'' && !in_double {
            in_single = !in_single;
            rest = &rest[c_len..];
            continue;
        }
        if !escaped && c == '"' && !in_single {
            in_double = !in_double;
            rest = &rest[c_len..];
            continue;
        }
        if token.is_none()
            && !in_single
            && !escaped
            && let Some(len) = status_len(rest, 0)
        {
            token = Some((text.len(), len, rest.starts_with("$?")));
            text.push_str(&rest[..len]);
            rest = &rest[len..];
            escaped = false;
            continue;
        }
        text.push(c);
        escaped = false;
        rest = &rest[c_len..];
    }
    let Some((at, len, question)) = token else {
        return;
    };
    let prefix = &text[..at];
    let suffix = text[at + len..].split("\\n").next().unwrap_or_default();
    if [prefix, suffix]
        .iter()
        .any(|part| part.contains('$') || part.contains('`'))
    {
        return;
    }
    let prefix = prefix.to_string();
    let suffix = suffix.trim_end().to_string();
    if let Some(echo) = out
        .iter_mut()
        .find(|e| e.prefix == prefix && e.suffix == suffix && e.question == question)
    {
        echo.one_is_no_match.push(one_is_no_match);
    } else {
        out.push(Echo {
            prefix,
            suffix,
            one_is_no_match: vec![one_is_no_match],
            question,
            values: Vec::new(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::EchoedStatus;

    fn failed(command: &str, output: &str) -> bool {
        let mut echoes = EchoedStatus::for_command(command);
        for line in output.lines() {
            echoes.observe(line);
        }
        echoes.failed()
    }

    /// Echoed statuses match the whole line around the number, and the last
    /// matching line for each echo decides.
    #[test]
    fn an_echoed_status_is_a_failure_only_when_its_last_line_is_non_zero() {
        let cases: &[(&str, &str, bool)] = &[
            // Plain and quoted forms, including blanks and multi-byte text.
            ("false; echo \"exit=$?\"", "exit=1", true),
            ("false; echo exit:$?", "exit:1", true),
            ("false; echo \"exit: $?\"", "exit: 1", true),
            ("false; echo \"exit code: $?\"", "exit code: 1", true),
            ("false; echo \"状态=$?\"", "状态=1", true),
            ("false; printf \"exit=$?\\n\"", "exit=1", true),
            ("false; echo $?", "1", true),
            ("false; Write-Output \"exit=$LASTEXITCODE\"", "exit=2", true),
            (
                "cmd /c exit 2; Write-Host \"exit=$LASTEXITCODE\"",
                "exit=2",
                true,
            ),
            ("cmd /c exit 1; echo \"exit=$LASTEXITCODE\"", "exit=1", true),
            ("cmd /c exit 2; echo $LASTEXITCODE", "2", true),
            // A zero status is success, and a whole line is required.
            ("false; echo \"exit=$?\"", "exit=0", false),
            ("false; echo $?", "0", false),
            ("false; echo \"exit=$?\"", "myexit=1", false),
            ("false; echo \"exit=$?\"", "exit=1x", false),
            ("false; echo \"exit=$?\"", "prefix exit=1", false),
            ("echo \"exit=1\"", "exit=1", false),
            // A literal token prints no status: a quoted `$?` or a backslash-escaped one.
            ("echo 42; echo '$?'", "42", false),
            ("false; echo \"exit=\\$?\"", "exit=\\1", false),
            // An escaped backslash still leaves the following token live.
            ("false; echo \\\\$?", "\\1", true),
            // A `$?` line above 255 is ignored rather than replacing an earlier
            // real status, and `$?` and `$LASTEXITCODE` are separate echoes.
            ("false; echo $?; wc -l < f", "1\n300", true),
            (
                "false; echo \"exit=$?\"; echo \"exit=$LASTEXITCODE\"",
                "exit=300",
                true,
            ),
            // Trailing blanks are aside.
            ("false; echo \"exit=$?\"", "exit=1   ", true),
            // Each echo keeps its last line, so later output wins.
            (
                "rg \"exit=1\" src; echo \"exit=$?\"",
                "exit=1\nexit=0",
                false,
            ),
            ("wc -l < f; echo $?", "42\n0", false),
            ("false; echo \"exit=$?\"", "exit=0\nexit=2", true),
            // Echoes with the same prefix and suffix pair their values in order.
            (
                "a; echo \"exit=$?\"; b; echo \"exit=$?\"",
                "exit=1\nexit=0",
                true,
            ),
            (
                "true; echo \"exit=$?\"; grep x f; echo \"exit=$?\"",
                "exit=0\nexit=1",
                false,
            ),
            // A value above 255 is not a `$?` status, but may be `$LASTEXITCODE`.
            ("false; echo \"exit=$?\"", "exit=300", false),
            (
                "cmd /c exit 300; echo \"exit=$LASTEXITCODE\"",
                "exit=300",
                true,
            ),
            // `echo` options are not part of the printed text.
            ("false; echo -n \"exit=$?\"", "exit=1", true),
            ("false; echo -ne \"exit=$?\"", "exit=1", true),
            ("false; echo -E \"exit=$?\"", "exit=1", true),
            // Several echoes: only the first failing still makes it a failure.
            (
                "false; echo \"first=$?\"; echo \"second=$?\"",
                "first=1\nsecond=0",
                true,
            ),
            (
                "true; echo \"first=$?\"; false; echo \"second=$?\"",
                "first=0\nsecond=2",
                true,
            ),
        ];
        for (command, output, expected) in cases {
            assert_eq!(
                failed(command, output),
                *expected,
                "command {command:?}, output {output:?}"
            );
        }
    }

    /// Exit 1 right after a no-match or false command is not a failure, and
    /// redirections keep that command visible before the echo.
    #[test]
    fn an_echoed_one_after_a_no_match_command_is_not_a_failure() {
        let cases: &[&str] = &[
            "grep foo file",
            "egrep foo file",
            "fgrep foo file",
            "rg foo file",
            "diff a b",
            "cmp a b",
            "test -f file",
            "[ -f file ]",
            "[[ -f file ]]",
            "/usr/bin/grep foo file",
            "grep x f 2>&1",
        ];
        for prior in cases {
            let command = format!("{prior}; echo \"exit=$?\"");
            assert!(
                !failed(&command, "exit=1"),
                "a no-match or false status is not a failure: {command:?}"
            );
            assert!(
                failed(&command, "exit=2"),
                "a real error status still is: {command:?}"
            );
        }
        assert!(
            !failed("grep x f 2>&1; echo \"exit=$?\"", "exit=1"),
            "`2>&1` must not hide grep as the command before the echo"
        );
        assert!(
            !failed("grep x f &>out; echo \"exit=$?\"", "exit=1"),
            "`&>` must not hide grep as the command before the echo"
        );
        // Only the command right before the echo excuses its 1.
        assert!(failed("grep foo file; true; echo \"exit=$?\"", "exit=1"));
        assert!(failed(
            "grep foo file | head -1; echo \"exit=$?\"",
            "exit=1"
        ));
        assert!(failed("false; echo \"exit=$?\"", "exit=1"));
    }

    /// What the parser deliberately misses: a status stored in a variable,
    /// `printf` conversions, an echo inside a nested shell, a redirect after
    /// the text, and a leading `\n`.
    #[test]
    fn status_echoes_outside_the_covered_forms_are_missed() {
        let cases: &[(&str, &str)] = &[
            ("rc=$?; echo $rc", "1"),
            ("printf \"%d\" $?", "1"),
            ("sh -c 'echo $?'", "1"),
            ("false; echo '$?'", "1"),
            ("false; echo \"exit=\\$?\"", "exit=\\1"),
            ("false; echo \"exit=$?\" >out", "exit=1"),
            ("false; echo -e \"\\nexit=$?\"", "exit=1"),
        ];
        for (command, output) in cases {
            assert!(
                !failed(command, output),
                "not recognised on purpose: {command:?}"
            );
        }
    }
}
