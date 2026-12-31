use std::io::{
    BufWriter,
    Write as _,
};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{
    Context,
    Result,
    bail,
};
use tokio::io::{
    AsyncBufRead,
    AsyncBufReadExt,
    BufReader,
};

use crate::ToolContext;

use super::super::BASH_LINE_CAP;

/// Byte index of the last **top-level** `|` in `command`: a pipe that is outside
/// single/double quotes and is not half of a `||`. Deliberately a lexer-lite
/// scan rather than a shell parser — but quote-aware, because the motivating
/// command is `cargo nextest run | grep -E 'Summary|FAIL'`, whose *only* real
/// pipe precedes a quoted one. A naive `rfind('|')` splits it inside the pattern
/// and every heuristic built on it misfires. `None` when there is no pipeline.
pub(super) fn last_top_level_pipe(command: &str) -> Option<usize> {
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
pub(super) fn pipeline_tail(command: &str) -> Option<&str> {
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

/// Programs whose exit status 1 means the pattern found nothing — not that the
/// work failed.
pub(super) const GREP_PROGRAMS: &[&str] = &["grep", "egrep", "fgrep", "rg"];

/// The program name at the end of a path (the last component after `/` or `\`).
pub(super) fn program_name(word: &str) -> &str {
    word.rsplit(['/', '\\']).next().unwrap_or(word)
}

/// True when the command's last pipeline stage is a grep. `grep` exits 1 purely
/// because nothing matched, which is not a failure of anything upstream — see
/// [`GREP_TAIL_NOTE`].
pub(super) fn has_grep_tail(command: &str) -> bool {
    let Some(tail) = pipeline_tail(command) else {
        return false;
    };
    let Some(word) = tail.split_whitespace().next() else {
        return false;
    };
    GREP_PROGRAMS.contains(&program_name(word))
}

/// Appended when a pipeline ending in `grep` exits 1 with nothing on stdout.
///
/// `[exit status: 1]` on `cargo nextest run … | grep -E 'Summary|FAIL'` means
/// *grep* found no match — the suite may well have passed. Read as a build
/// failure it costs the whole suite again: one observed session re-ran 5,289
/// tests six times, varying only the grep.
const GREP_TAIL_NOTE: &str = "note: the trailing grep matched nothing (exit 1 is grep's no-match, \
                              not necessarily a failure of the earlier command)";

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
pub(super) async fn read_line_capped<R: AsyncBufRead + Unpin>(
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

/// Who started a run and who waits for it, which decides what hrdr's notes on its
/// output can advise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunPlace {
    Foreground,
    Background,
    /// One run of a repeating watch, started by hrdr rather than by a call.
    RepeatingWatch,
}

impl RunPlace {
    /// What the timeout message adds for a command that waited rather than
    /// worked: hrdr cannot see another program's lock, so it can only say "if".
    /// The background is advised only where a report reaches the agent after
    /// its turn ends; a sub-agent is told to use the foreground.
    fn timeout_advice(self, after_turn_end: crate::AfterTurnEnd) -> &'static str {
        use crate::AfterTurnEnd;
        match self {
            Self::Foreground => match after_turn_end {
                AfterTurnEnd::Woken | AfterTurnEnd::WaitedFor => {
                    "; if it may have been waiting on a lock or a queue, run it with \
                     `background: true` and a timeout_secs that covers the wait"
                }
                AfterTurnEnd::NotWoken => {
                    "; if it may have been waiting on a lock or a queue, run it in the \
                     foreground with a larger timeout_secs that covers the wait"
                }
            },
            Self::Background | Self::RepeatingWatch => "",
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
    place: RunPlace,
    ctx: &ToolContext,
) -> Result<CommandRun> {
    // Looked up *before* the run, so this run's own spool (recorded at the end)
    // can't answer for itself: the note is about output the model already had.
    // A repeating watch gets no such note: the model did not re-run it, and the
    // earlier output is about another event.
    let prior_spool = if place == RunPlace::RepeatingWatch {
        None
    } else {
        ctx.spooled_output_for(command)
    };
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
    // Lines a status-echoing `echo`/`printf` in the command prints are matched
    // as they are ingested, before any display cap or spill can hide them.
    let mut status_echoes = super::echoed_status::EchoedStatus::for_command(command);

    macro_rules! ingest_line {
        ($line:expr) => {{
            let owned: String = $line;
            let line: &str = &owned;
            status_echoes.observe(line);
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
                        if let Ok((p, f)) = crate::create_overflow_file(&overflow_dir, "shell") {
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
                 run a narrower command{}]",
                timeout.as_secs(),
                place.timeout_advice(ctx.after_turn_end)
            );
            msg.push('\n');
            ingest_line!(msg);
            ctx.record_shell_failure();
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
    // A grep tail that matched nothing: exit 1 is grep's verdict, not the
    // upstream command's. Computed once here so the note below and the
    // shell-failure signal cannot agree on one and not the other. Gated on
    // empty stdout — if grep printed matches and something else still failed,
    // exit 1 means what it says.
    let grep_no_match =
        status.and_then(|s| s.code()) == Some(1) && stdout_bytes == 0 && has_grep_tail(command);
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
        if !grep_no_match {
            ctx.record_shell_failure();
        }
    }
    // An echoed status counts too when the shell call itself exited 0.
    if status_echoes.failed() {
        ctx.record_shell_failure();
    }

    // Flush the overflow file (drop closes it).
    if let Some(mut f) = overflow_file.take() {
        let _ = f.flush();
    }

    // ---- result notes: appended to whichever body is returned below ----
    let mut notes = String::new();
    if grep_no_match {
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
    // `overflow_preview` so every tool that spills output produces one marker
    // format.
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
    let run = finish(format!("{body}{notes}"), timed_out, passed, exit_code)?;
    Ok(CommandRun {
        saved_output: overflow_path,
        ..run
    })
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
    /// The file that holds the whole output, when it was over the display cap.
    pub saved_output: Option<std::path::PathBuf>,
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
        saved_output: None,
    })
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
pub(super) fn cap_display(
    text: &str,
    max_bytes: usize,
    max_lines: usize,
    from_tail: bool,
) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    crate::collect_lines(&lines, max_lines, max_bytes, from_tail)
}
