//! Process-level coverage for `hrdr run` — the headless single-turn command —
//! driven against a self-contained mock endpoint (see `common`).
//!
//! The unit tests in `hrdr-agent` already drive `Agent::run` below the process
//! boundary. These run the *built binary* instead, so they exercise everything
//! `main.rs` adds on top: identity settling, config loading, the startup
//! checks, and — the point of the file — the stdout/stderr/exit-code contract
//! that scripts and CI depend on.
//!
//! ## Observed stdout / stderr / exit contract (`hrdr run`)
//!
//! Default (no `--json`, no `--quiet`):
//!   * stdout — the assistant reply text, streamed verbatim (no per-delta
//!     newline), with a single trailing newline at end of turn (`TurnDone`).
//!   * stderr — tool/usage "chrome": `⚙ <tool> <args>` at a
//!     tool start, streamed tool output, `✓/✗ <tool>` at tool end, a
//!     `[usage] ctx … · out …` line, `[notice]` lines, MCP/hook notes, plus any
//!     startup warnings (e.g. a missing API key). Nothing a script parses.
//!     Coloured only when stderr is a terminal, `NO_COLOR` is unset and `TERM`
//!     is not `dumb` — so everything captured below is plain text, and the
//!     colour path is exercised from a pty in `headless_tty.rs`.
//!   * exit — `0` on a completed turn.
//!
//! `--json`:
//!   * stdout — one JSON object per line, one per `AgentEvent`. Types seen:
//!     `prompt` (the run's first input), `text`, `reasoning`, `tool_start`,
//!     `tool_output`, `tool_end`, `history`, `notice`, `steer` (later queued
//!     input), `todo`, `usage`, `done`. A turn ends with exactly one
//!     `{"type":"done","reason":…}` as its final line (`completed` or
//!     `max_steps`). `usage` carries `prompt_tokens`, `completion_tokens`,
//!     `cached_prompt_tokens`, `reasoning_tokens`, `cost_usd`, `session_cost_usd`,
//!     `cost_partial`.
//!   * on a failure — a final `{"type":"error","kind":…,"message":…}` line on
//!     stdout (`kind` is `provider`, `max_cost`, `config` or `other`), AND the
//!     process exits with its class's code (the binary prints `Error: …` to
//!     stderr via `print_error`).
//!
//! `--quiet`: stdout is the reply text only; the stderr chrome is suppressed.
//!
//! Exit codes: `0` success; `1` a `user_prompt` hook blocked the prompt; `2`
//! clap's argument parsing error (printed by clap, no JSON event); `3`
//! tool-round limit reached; `4` cost cap reached; `5` provider/model error and
//! any other failure during the run; `6` config or usage error, including a
//! cost cap that cannot be enforced because the model is unpriced.

// Its own test binary: it does NOT get the library's `#[cfg(test)]` code, so it
// links the sandbox ctor itself. Without this the test would run against the
// developer's real `$HOME`. `every_test_binary_is_sandboxed` fails the build for
// a `tests/*.rs` that omits it.
extern crate hrdr_test_support;

mod common;

use std::process::{Command, Output};

use common::{
    Chat, MockServer, stop_chunk, text_chunk, tool_args_chunk, tool_calls_stop_chunk,
    tool_start_chunk, write_config, write_config_with,
};

/// Run `hrdr <args…>` against `server`, in throwaway HOME/XDG/cwd dirs so the
/// developer's real config and sessions are never read or written.
fn run_hrdr(server: &MockServer, args: &[&str]) -> Output {
    run_hrdr_in(server, args, None)
}

/// As [`run_hrdr`], but with extra environment for the child process.
fn run_hrdr_env(server: &MockServer, args: &[&str], env: &[(&str, &str)]) -> Output {
    run_hrdr_inner(server, args, None, env)
}

/// As [`run_hrdr`], but a caller-provided project dir (for tests that pre-seed a
/// file the model will read). When `None`, a fresh tempdir is used.
fn run_hrdr_in(server: &MockServer, args: &[&str], project: Option<&std::path::Path>) -> Output {
    run_hrdr_inner(server, args, project, &[])
}

/// As [`run_hrdr`], but against a HOME the caller already populated — for a test
/// whose config needs keys [`write_config`] does not write. The caller owns the
/// tempdir, so it must outlive the call.
fn run_hrdr_with_home(server: &MockServer, home: &std::path::Path, args: &[&str]) -> Output {
    run_hrdr_inner_with_home(server, args, None, &[], Some(home))
}

fn run_hrdr_inner(
    server: &MockServer,
    args: &[&str],
    project: Option<&std::path::Path>,
    env: &[(&str, &str)],
) -> Output {
    run_hrdr_inner_with_home(server, args, project, env, None)
}

fn run_hrdr_inner_with_home(
    server: &MockServer,
    args: &[&str],
    project: Option<&std::path::Path>,
    env: &[(&str, &str)],
    preset_home: Option<&std::path::Path>,
) -> Output {
    let fresh_home = tempfile::tempdir().expect("temp home");
    let home = preset_home.unwrap_or_else(|| fresh_home.path());
    if preset_home.is_none() {
        write_config(home, &server.base_url());
    }
    let fresh = tempfile::tempdir().expect("temp project");
    let cwd = project.unwrap_or_else(|| fresh.path());
    spawn_hrdr(home, cwd, args, env)
}

/// As [`run_hrdr_in`], but in a pre-trusted project so tools gated by the
/// trust store (delegation, shell) run instead of the headless jail.
fn run_hrdr_trusted(server: &MockServer, args: &[&str], project: &std::path::Path) -> Output {
    let home = tempfile::tempdir().expect("temp home");
    write_config(home.path(), &server.base_url());
    let canonical = std::fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    std::fs::create_dir_all(home.path().join("hrdr")).unwrap();
    std::fs::write(
        home.path().join("hrdr").join("trusted-dirs"),
        format!("{}\n", canonical.display()),
    )
    .expect("seed trusted-dirs");
    spawn_hrdr(home.path(), project, args, &[])
}

fn spawn_hrdr(
    home: &std::path::Path,
    cwd: &std::path::Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hrdr"));
    cmd.args(args);
    cmd.current_dir(cwd);
    for (key, value) in [
        ("HOME", home),
        ("USERPROFILE", home),
        ("APPDATA", home),
        ("LOCALAPPDATA", home),
        ("XDG_CONFIG_HOME", home),
        ("XDG_DATA_HOME", home),
        ("XDG_STATE_HOME", home),
        ("XDG_CACHE_HOME", home),
    ] {
        cmd.env(key, value);
    }
    // The developer's own model/key must not reach the child; the config.toml is
    // the only identity source.
    for key in ["HRDR_MODEL", "HRDR_API_KEY", "RUST_LOG"] {
        cmd.env_remove(key);
    }
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.output().expect("spawn hrdr")
}

/// Parse a `--json` run's stdout into its JSON event objects.
fn json_events(out: &Output) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("line is not JSON: {line:?} ({e})"))
        })
        .collect()
}

#[test]
fn config_diagnostic_path_style_startup_refusals() {
    let server = MockServer::start(vec![]);
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("hrdr/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    for (setting, style) in [
        ("unix_style_paths = true\n", true),
        ("unix_style_paths = false\n", false),
        ("", true),
        ("unix_style_paths = 'false'\n", true),
        ("unix_style_paths = false\nbroken = [\n", true),
    ] {
        let text = format!("{setting}max_tokens = 'C:\\reason\\unchanged'\n");
        std::fs::write(&path, &text).unwrap();
        let out = run_hrdr_with_home(&server, home.path(), &["run", "unused"]);
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(6), "{stderr}");
        let errors = hrdr_agent::config_file_errors(&path);
        assert_eq!(errors.len(), 1);
        assert!(stderr.contains(&errors[0]), "{stderr}");
        assert!(
            stderr.contains(&format!(
                "{}: could not parse config file:",
                hrdr_tools::display_path(&path, style)
            )),
            "{stderr}"
        );
        if setting == "unix_style_paths = true\n"
            || setting == "unix_style_paths = false\n"
            || setting.is_empty()
        {
            assert!(stderr.contains(r"C:\reason\unchanged"), "{stderr}");
        }
    }
    for style in [true, false] {
        let text =
            format!("unix_style_paths = {style}\n[providers.claude]\n[providers.anthropic]\n");
        std::fs::write(&path, &text).unwrap();
        let out = run_hrdr_with_home(&server, home.path(), &["run", "unused"]);
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(6), "{stderr}");
        let error = hrdr_agent::provider_alias_collision_error(&text, &path).unwrap();
        assert_eq!(stderr.trim_end(), error);
    }
}

/// A scripted plain-text turn: one text delta, a stop, the DONE sentinel.
fn text_turn(text: &str) -> Chat {
    Chat::Sse(vec![
        text_chunk("c1", text),
        stop_chunk("c1"),
        "[DONE]".to_string(),
    ])
}

// ── 1. plain streamed text turn ──────────────────────────────────────────────

/// `hrdr run "<prompt>"` streams the model's reply to stdout and exits 0.
#[test]
fn run_streams_plain_text_to_stdout() {
    let server = MockServer::start(vec![text_turn("Hello from the mock endpoint.")]);
    let out = run_hrdr(&server, &["run", "say hello"]);

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "exit {:?}\nstdout: {stdout}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("Hello from the mock endpoint."),
        "reply text must reach stdout, got: {stdout:?}"
    );
}

/// Captured stderr is plain text. `hrdr run … 2>build.log` should leave a log a
/// person can read, and a pipe is not a terminal.
///
/// Asserts the chrome was actually produced first: "no escape codes" is trivially
/// true of output that never happened, and that is the shape of check that passes
/// forever after the thing it guards stops running.
#[test]
fn captured_stderr_carries_no_escape_codes() {
    let project = tempfile::tempdir().expect("temp project");
    let file = project.path().join("note.txt");
    std::fs::write(&file, "the-secret-content").unwrap();
    let args_json = serde_json::to_string(&serde_json::json!({
        "path": file.to_string_lossy(),
    }))
    .unwrap();
    let server = MockServer::start(vec![
        Chat::Sse(vec![
            tool_start_chunk("c1", "call_1", "read"),
            tool_args_chunk("c1", &args_json),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        text_turn("Read it."),
    ]);

    let out = run_hrdr_in(&server, &["run", "read the note"], Some(project.path()));
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert!(
        stderr.contains("read") && stderr.contains("[usage]"),
        "the chrome this test is about must have run: {stderr:?}"
    );
    assert!(
        !stderr.contains('\x1b'),
        "a captured stderr must be plain text: {stderr:?}"
    );
}

// ── 2. tool round trip ───────────────────────────────────────────────────────

/// A turn that calls a tool (`read` of a temp file), gets the result, then
/// answers — the whole round completes and exits 0. The reply text and the
/// read file content are distinct strings, so seeing the reply proves the
/// second model call (post-tool) ran, not just the first.
#[test]
fn run_completes_a_tool_round_trip() {
    let project = tempfile::tempdir().expect("temp project");
    let file = project.path().join("note.txt");
    std::fs::write(&file, "the-secret-content").unwrap();
    let args_json = serde_json::to_string(&serde_json::json!({
        "path": file.to_string_lossy(),
    }))
    .unwrap();

    let server = MockServer::start(vec![
        // Model call 1: ask to read the file.
        Chat::Sse(vec![
            tool_start_chunk("c1", "call_1", "read"),
            tool_args_chunk("c1", &args_json),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        // Model call 2: the final answer, after the tool result is fed back.
        text_turn("I read the file successfully."),
    ]);

    let out = run_hrdr_in(&server, &["run", "read the note"], Some(project.path()));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "exit {:?}\nstdout: {stdout}\nstderr: {stderr}",
        out.status.code()
    );
    assert!(
        stdout.contains("I read the file successfully."),
        "the post-tool answer must reach stdout, got: {stdout:?}"
    );
    // The tool chrome lands on stderr (default, not quiet): the `read` ran.
    assert!(
        stderr.contains("read"),
        "the tool-start chrome names the tool on stderr, got: {stderr:?}"
    );
}

// ── 3. NDJSON stream (`--json`) ──────────────────────────────────────────────

/// `--json`: every stdout line is a JSON object, a `usage` event carries the
/// documented numeric fields, and the turn's final line is `{"type":"done"}`.
#[test]
fn run_json_emits_well_formed_ndjson() {
    let server = MockServer::start(vec![text_turn("streamed reply")]);
    let out = run_hrdr(&server, &["run", "--json", "hi"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "exit {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );

    let lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(!lines.is_empty(), "some NDJSON must be emitted");

    // EVERY line parses as a JSON object with a string `type`.
    let events: Vec<serde_json::Value> = lines
        .iter()
        .map(|l| {
            serde_json::from_str(l).unwrap_or_else(|e| panic!("line is not JSON: {l:?} ({e})"))
        })
        .collect();
    for ev in &events {
        assert!(
            ev.get("type").and_then(|t| t.as_str()).is_some(),
            "every event has a string `type`: {ev}"
        );
    }

    // The run's opening input is labelled `prompt`, not `steer`.
    assert_eq!(
        events.first(),
        Some(&serde_json::json!({"type": "prompt", "text": "hi"})),
        "the first event is the prompt: {events:?}"
    );
    assert!(
        events.iter().all(|e| e["type"] != "steer"),
        "no later input was queued, so nothing is a steer: {events:?}"
    );

    // The reply text is carried by a `text` event.
    assert!(
        events.iter().any(|e| e["type"] == "text"
            && e["text"]
                .as_str()
                .is_some_and(|t| t.contains("streamed reply"))),
        "a text event carries the reply: {events:?}"
    );

    // A `usage` event carries the documented fields (counts are numbers; the
    // optional token fields may be null but must be present).
    let usage = events
        .iter()
        .find(|e| e["type"] == "usage")
        .expect("a usage event is emitted");
    assert!(usage["prompt_tokens"].is_number(), "usage: {usage}");
    assert!(usage["completion_tokens"].is_number(), "usage: {usage}");
    for field in [
        "cached_prompt_tokens",
        "reasoning_tokens",
        "cost_usd",
        "session_cost_usd",
        "cost_partial",
    ] {
        assert!(usage.get(field).is_some(), "usage missing {field}: {usage}");
    }

    // The turn ends with exactly one `done`, carrying its reason, and it is the
    // final line.
    let done = events.last().expect("a done event");
    assert_eq!(done["type"], "done", "the last event is `done`: {events:?}");
    assert_eq!(
        done["reason"], "completed",
        "a finished turn reports why it ended: {done}"
    );
    assert_eq!(
        events.iter().filter(|e| e["type"] == "done").count(),
        1,
        "exactly one `done`"
    );
}

/// `--json` on a provider error: a `{"type":"error","kind":"provider",…}` line
/// on stdout and the provider exit code. The mock returns HTTP 400 (a terminal,
/// non-retryable status), so the turn fails deterministically without burning
/// the retry budget.
#[test]
fn run_json_reports_errors_as_a_json_event_and_exits_nonzero() {
    let server = MockServer::start(vec![Chat::Status(400)]);
    let out = run_hrdr(&server, &["run", "--json", "hi"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(5),
        "a provider error exits with the provider code; stdout: {stdout}"
    );
    let err = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|e| e["type"] == "error")
        .unwrap_or_else(|| panic!("an error event must be on stdout, got: {stdout:?}"));
    assert_eq!(err["kind"], "provider", "the error is classified: {err}");
    assert!(
        err["message"].as_str().is_some_and(|m| !m.is_empty()),
        "the error event carries a message: {err}"
    );
}

// ── 4. network failure ───────────────────────────────────────────────────────

/// A server that accepts the request then drops the connection mid-response is
/// a network failure: the run exits non-zero and puts a diagnostic on stderr
/// (there is no `--json`, so nothing structured is expected on stdout).
///
/// A dropped connection is classified transient, so the turn loop retries with
/// backoff before giving up — hence the diagnostic is asserted loosely and the
/// test carries no tight timing.
///
/// The shipped budget is ten attempts over ~6¼ minutes, which no test may sit
/// through, so the child is given two: one real retry (~5s of real backoff,
/// covering the path this test is about) and then the give-up it asserts on.
#[test]
fn run_reports_a_network_failure_on_stderr_and_exits_nonzero() {
    // Enough Drops to outlast the retry budget set below.
    let server = MockServer::start(vec![
        Chat::Drop,
        Chat::Drop,
        Chat::Drop,
        Chat::Drop,
        Chat::Drop,
        Chat::Drop,
    ]);
    let out = run_hrdr_env(&server, &["run", "hi"], &[("HRDR_RETRY_ATTEMPTS", "2")]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(5),
        "a network failure is a provider error.\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !stderr.trim().is_empty(),
        "a diagnostic must land on stderr, got empty stderr (stdout: {stdout:?})"
    );
}

// ── 5. max-cost enforcement ──────────────────────────────────────────────────

/// `--max-cost 0` trips the budget before any model call: the cap-exhausted
/// check is model-agnostic (`spent 0 ≥ cap 0`), so the run stops with the
/// cost-cap exit code, the cap message printed once on stderr, and the endpoint
/// is never hit.
#[test]
fn run_max_cost_zero_stops_before_any_model_call() {
    // The queue is a poisoned pill: any request pops a 500, so if the run were
    // to reach the endpoint the failure mode would differ from a budget stop.
    let server = MockServer::start(vec![Chat::Status(500)]);
    let out = run_hrdr(&server, &["run", "--max-cost", "0", "hi"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(4),
        "a tripped cost budget exits with the cost code.\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert_eq!(
        stderr.matches("cost budget exhausted").count(),
        1,
        "the cap message appears once on stderr: {stderr:?}"
    );
    assert!(
        !stdout.contains("cost budget exhausted"),
        "the plain run reports the cap on stderr only: {stdout:?}"
    );
    assert!(
        stderr.contains("est.") && stderr.contains("cap"),
        "stderr names the budget as the reason, got: {stderr:?}"
    );
    assert!(
        server.chat_bodies().is_empty(),
        "the cap stopped the run before any model call"
    );
}

/// A negative/invalid `--max-cost` is rejected up front (before any turn),
/// with the config/usage exit code.
#[test]
fn run_rejects_a_negative_max_cost() {
    let server = MockServer::start(vec![text_turn("unused")]);
    let out = run_hrdr(&server, &["run", "--max-cost=-1", "hi"]);
    assert_eq!(
        out.status.code(),
        Some(6),
        "a negative cap is a usage error: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `--json --max-steps 1` stops after one tool round with `max_steps` on
/// `done` and the step-limit exit code; the opening input is still `prompt`.
#[test]
fn run_json_reports_max_steps_on_done_and_its_own_exit_code() {
    let project = tempfile::tempdir().expect("temp project");
    let file = project.path().join("note.txt");
    std::fs::write(&file, "the-secret-content").unwrap();
    let args_json = serde_json::to_string(&serde_json::json!({
        "path": file.to_string_lossy(),
    }))
    .unwrap();
    let server = MockServer::start(vec![
        Chat::Sse(vec![
            tool_start_chunk("c1", "call_1", "read"),
            tool_args_chunk("c1", &args_json),
            tool_calls_stop_chunk("c1"),
            "[DONE]".to_string(),
        ]),
        text_turn("wrapped up"),
    ]);
    let out = run_hrdr_in(
        &server,
        &["run", "--json", "--max-steps", "1", "read the note"],
        Some(project.path()),
    );
    assert_eq!(
        out.status.code(),
        Some(3),
        "exit {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let events = json_events(&out);
    assert_eq!(
        events.first(),
        Some(&serde_json::json!({"type": "prompt", "text": "read the note"})),
        "the opening input is the prompt: {events:?}"
    );
    let done = events.last().expect("a done event");
    assert_eq!(done["type"], "done", "the last event is `done`: {events:?}");
    assert_eq!(done["reason"], "max_steps", "the limit is on done: {done}");
}

/// `--json --max-cost 0` stops before any model call, reports one classified
/// `error` for the cap (no separate `notice`), and exits with the cost code.
#[test]
fn run_json_reports_max_cost_once_with_its_own_exit_code() {
    let server = MockServer::start(vec![Chat::Status(500)]);
    let out = run_hrdr(&server, &["run", "--json", "--max-cost", "0", "hi"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(4),
        "exit {:?}\nstdout: {stdout}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        stdout.matches("cost budget exhausted").count(),
        1,
        "the cost-cap message appears once: {stdout:?}"
    );
    let events = json_events(&out);
    let errs: Vec<_> = events.iter().filter(|e| e["type"] == "error").collect();
    assert_eq!(errs.len(), 1, "one error event: {events:?}");
    assert_eq!(errs[0]["kind"], "max_cost", "classified as cost: {errs:?}");
    assert!(
        errs[0]["message"].as_str().is_some_and(|m| {
            m.contains("cost budget exhausted") && m.contains("est.") && m.contains("cap")
        }),
        "the message names the budget: {errs:?}"
    );
    assert!(
        events.iter().all(|e| {
            e["type"] != "notice"
                || !e["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("cost budget"))
        }),
        "no duplicate notice carries the cap: {events:?}"
    );
    assert!(
        server.chat_bodies().is_empty(),
        "the cap stopped the run before any model call"
    );
}

/// A failure before the turn starts still emits the `--json` `error` event —
/// here an unknown provider — with the config exit code.
#[test]
fn run_json_reports_a_pre_run_config_error_and_exits_with_the_config_code() {
    let server = MockServer::start(vec![text_turn("unused")]);
    let out = run_hrdr(
        &server,
        &[
            "--model",
            "nosuchprovider://some-model",
            "run",
            "--json",
            "hi",
        ],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(6),
        "exit {:?}\nstdout: {stdout}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let events = json_events(&out);
    let errs: Vec<_> = events.iter().filter(|e| e["type"] == "error").collect();
    assert_eq!(errs.len(), 1, "one error event on stdout: {events:?}");
    assert_eq!(errs[0]["kind"], "config", "classified as config: {errs:?}");
    assert!(
        errs[0]["message"]
            .as_str()
            .is_some_and(|m| { m.contains("unknown provider") && m.contains("nosuchprovider") }),
        "names the unknown provider: {errs:?}"
    );
}

/// A `max_cost` run on an unpriced model refuses at preflight with the config
/// exit code (not a provider failure): the cap cannot be enforced.
#[test]
fn run_json_reports_an_unpriced_cap_refusal_and_exits_with_the_config_code() {
    let server = MockServer::start(vec![text_turn("unused")]);
    let out = run_hrdr(
        &server,
        &[
            "--model",
            "mock://unpriced-mock-model",
            "run",
            "--json",
            "--max-cost",
            "1",
            "hi",
        ],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(6),
        "exit {:?}\nstdout: {stdout}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let events = json_events(&out);
    let errs: Vec<_> = events.iter().filter(|e| e["type"] == "error").collect();
    assert_eq!(errs.len(), 1, "one error event: {events:?}");
    assert_eq!(errs[0]["kind"], "config", "classified as config: {errs:?}");
    assert!(
        errs[0]["message"]
            .as_str()
            .is_some_and(|m| { m.contains("unpriced model") && m.contains("unpriced-mock-model") }),
        "names the unpriced model: {errs:?}"
    );
    assert!(
        server.chat_bodies().is_empty(),
        "the unpriced refusal stopped the run before any model call"
    );
}

/// A `StartupPlan::Exit` refusal (here the placeholder model on an endpoint
/// that advertises a model list) exits with the provider code and emits the
/// classified `--json` error.
#[test]
fn run_refuses_a_placeholder_model_at_startup_with_the_provider_code() {
    let server = MockServer::start(vec![text_turn("unused")]);
    let out = run_hrdr(
        &server,
        &["--model", "mock://default", "run", "--json", "hi"],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(5),
        "exit {:?}\nstdout: {stdout}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let events = json_events(&out);
    let errs: Vec<_> = events.iter().filter(|e| e["type"] == "error").collect();
    assert_eq!(errs.len(), 1, "one error event: {events:?}");
    assert_eq!(
        errs[0]["kind"], "provider",
        "a startup refusal is classified as provider: {errs:?}"
    );
    assert!(
        errs[0]["message"]
            .as_str()
            .is_some_and(|m| m.contains("name one") && m.contains("default")),
        "names the placeholder refusal: {errs:?}"
    );
    assert!(
        server.chat_bodies().is_empty(),
        "the startup refusal stopped the run before any model call"
    );
}

/// A `user_prompt` hook block is a generic failure (`other`, exit 1), not a
/// provider error, and the model is never called.
#[test]
fn run_json_reports_a_user_prompt_hook_block_as_other_and_exits_one() {
    let server = MockServer::start(vec![text_turn("unused")]);
    let home = tempfile::tempdir().expect("temp home");
    write_config_with(
        home.path(),
        &server.base_url(),
        "[[hooks]]\nevent = \"user_prompt\"\nrun = \"exit 2\"\n",
    );
    let out = run_hrdr_with_home(&server, home.path(), &["run", "--json", "hi"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(1),
        "exit {:?}\nstdout: {stdout}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let events = json_events(&out);
    let errs: Vec<_> = events.iter().filter(|e| e["type"] == "error").collect();
    assert_eq!(errs.len(), 1, "one error event: {events:?}");
    assert_eq!(errs[0]["kind"], "other", "classified as other: {errs:?}");
    assert!(
        errs[0]["message"]
            .as_str()
            .is_some_and(|m| m.contains("blocked by user_prompt hook")),
        "names the hook block: {errs:?}"
    );
    assert!(
        server.chat_bodies().is_empty(),
        "a blocked prompt never reaches the model"
    );
}

/// A step-limited first turn followed by a completed delivery turn still exits
/// with the step-limit code: the run's class is "any turn hit the limit", not
/// the last turn's reason.
#[test]
fn run_exits_max_steps_when_an_earlier_turn_hit_the_limit() {
    let agent_args = serde_json::json!({
        "agent": "explore",
        "description": "worker",
        "prompt": "SUBAGENT_LIMIT_TASK"
    })
    .to_string();
    let turn =
        |id: &str, reply: &str| vec![text_chunk(id, reply), stop_chunk(id), "[DONE]".to_string()];
    let server = MockServer::start(vec![
        Chat::When {
            matches: Box::new(|body: &str| {
                body.contains("kick off a worker")
                    && !body.contains("Started background task")
                    && !body.contains("worker done")
            }),
            lines: vec![
                tool_start_chunk("m1", "call_agent", "agent"),
                tool_args_chunk("m1", &agent_args),
                tool_calls_stop_chunk("m1"),
                "[DONE]".to_string(),
            ],
        },
        Chat::When {
            matches: Box::new(|body: &str| {
                body.contains("kick off a worker")
                    && body.contains("Started background task")
                    && !body.contains("worker done")
            }),
            lines: turn("m2", "wrapped up"),
        },
        Chat::When {
            matches: Box::new(|body: &str| {
                body.contains("SUBAGENT_LIMIT_TASK") && !body.contains("kick off a worker")
            }),
            lines: turn("s1", "worker done"),
        },
        Chat::When {
            matches: Box::new(|body: &str| {
                body.contains("kick off a worker") && body.contains("worker done")
            }),
            lines: turn("m3", "report received"),
        },
    ]);
    let project = tempfile::tempdir().expect("temp project");
    let out = run_hrdr_trusted(
        &server,
        &["run", "--json", "--max-steps", "1", "kick off a worker"],
        project.path(),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(3),
        "exit {:?}\nstdout: {stdout}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let events = json_events(&out);
    let dones: Vec<_> = events.iter().filter(|e| e["type"] == "done").collect();
    assert_eq!(dones.len(), 2, "two turns ran: {events:?}");
    assert_eq!(
        dones[0]["reason"], "max_steps",
        "the first turn hit the limit: {dones:?}"
    );
    assert_eq!(
        dones[1]["reason"], "completed",
        "the delivery turn finished: {dones:?}"
    );
    assert!(
        stdout.contains("report received"),
        "the delivery turn ran: {stdout}"
    );
}

/// `hrdr run --help` prints the whole exit-code table, every code `run_exit`
/// defines (0–6), with its meaning and `--json` label.
#[test]
fn run_help_lists_every_exit_code() {
    let out = Command::new(env!("CARGO_BIN_EXE_hrdr"))
        .args(["run", "--help"])
        .output()
        .expect("spawn hrdr");
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    let flat = help.split_whitespace().collect::<Vec<_>>().join(" ");
    for row in [
        "0 success — done reason `completed`",
        "1 a `user_prompt` hook blocked the prompt — error kind `other`",
        "2 argument parsing error, printed by clap; no JSON event",
        "3 tool-round limit reached (`--max-steps`) — done reason `max_steps`",
        "4 cost cap reached (`max_cost`) — error kind `max_cost`",
        "5 provider/model error (model, request, auth) and any other failure during the run — error kind `provider`",
        "6 config or usage error, including a cost cap that cannot be enforced because the model is unpriced — error kind `config`",
    ] {
        assert!(flat.contains(row), "run --help missing {row:?}:\n{help}");
    }
}

/// A mistyped `--auto-compact` is warned about, never dropped silently: the
/// failure mode of an `and_then`-swallowed parse is compaction left ON for a
/// user who meant to disable it. The run proceeds (exit 0) but names the flag
/// on stderr, like the `--sandbox` arm.
#[test]
fn run_warns_on_a_mistyped_auto_compact() {
    let server = MockServer::start(vec![text_turn("unused")]);
    let out = run_hrdr(&server, &["run", "--auto-compact", "falze", "hi"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "a mistyped toggle is a warning, not a usage error: {stderr:?}"
    );
    assert!(
        stderr.contains("auto-compact"),
        "stderr names the flag: {stderr:?}"
    );
}

/// A mistyped `--auto-compact-size` is warned about and the current setting kept,
/// never dropped silently — the run proceeds (exit 0) with the flag named on
/// stderr, like `--auto-compact`.
#[test]
fn run_warns_on_a_mistyped_auto_compact_size() {
    let server = MockServer::start(vec![text_turn("unused")]);
    let out = run_hrdr(&server, &["run", "--auto-compact-size", "bogus", "hi"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "a mistyped size is a warning, not a usage error: {stderr:?}"
    );
    assert!(
        stderr.contains("auto-compact-size") && stderr.contains("keeping"),
        "stderr names the flag and says what was kept: {stderr:?}"
    );
    assert!(
        stderr.contains("must be a percentage"),
        "and repeats the parser's own reason: {stderr:?}"
    );
}

/// An absolute size below the floor is warned about the same way, and the run
/// proceeds: the agent falls back to the context-full trigger at run time.
#[test]
fn run_warns_on_an_auto_compact_size_below_the_floor() {
    let server = MockServer::start(vec![text_turn("unused")]);
    let out = run_hrdr(&server, &["run", "--auto-compact-size", "10000", "hi"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "a below-floor size is a warning, not a usage error: {stderr:?}"
    );
    assert!(
        stderr.contains("auto-compact-size") && stderr.contains("16384"),
        "the warning names the floor: {stderr:?}"
    );
}

// ── 6. a rejected optional parameter ─────────────────────────────────────────

/// REGRESSION, process level: a provider that refuses an optional parameter used
/// to end the session. A 400 is neither a context overflow nor transient, so
/// nothing retried it — and because the recovery that did exist wrapped the
/// *summarizer* call only, compaction kept working while every real turn died.
///
/// The unit tests cover the negotiation itself. This one exists to prove it
/// survives the process boundary: a real `hrdr run`, a real config carrying the
/// parameter, the real exit-code contract.
#[test]
fn run_drops_a_rejected_parameter_and_finishes_the_turn() {
    let server = MockServer::start(vec![
        Chat::StatusBody(
            400,
            r#"{"error":{"message":"Unsupported parameter: temperature"}}"#.to_string(),
        ),
        text_turn("recovered"),
    ]);
    let home = tempfile::tempdir().expect("temp home");
    write_config_with(home.path(), &server.base_url(), "temperature = 0.7\n");
    let out = run_hrdr_with_home(&server, home.path(), &["run", "hi"]);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "the turn must survive the rejection.\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert_eq!(stdout, "recovered\n", "the reply still reaches stdout");
    assert!(
        stderr.contains("rejected `temperature`"),
        "the user is told their configured parameter was dropped, got: {stderr:?}"
    );

    // The wire is the real assertion: the parameter went out once and never
    // again. Asserting only on the reply would pass just as well if hrdr had
    // retried with the same body and the mock had simply run out of errors.
    let bodies = server.chat_bodies();
    assert_eq!(bodies.len(), 2, "rejected once, then retried: {bodies:#?}");
    assert!(
        bodies[0].get("temperature").is_some(),
        "the first attempt carried the configured parameter: {bodies:#?}"
    );
    assert!(
        bodies[1].get("temperature").is_none(),
        "the retry omits it: {bodies:#?}"
    );
}

/// The same recovery under `--json`: the drop is reported as a `notice` event
/// and the turn still ends with exactly one `done`, so a script consuming the
/// stream sees a clean turn rather than an error.
#[test]
fn run_json_reports_a_dropped_parameter_as_a_notice() {
    let server = MockServer::start(vec![
        Chat::StatusBody(
            400,
            r#"{"error":{"message":"Unrecognized request argument supplied: top_p"}}"#.to_string(),
        ),
        text_turn("ok"),
    ]);
    let home = tempfile::tempdir().expect("temp home");
    write_config_with(home.path(), &server.base_url(), "top_p = 0.9\n");
    let out = run_hrdr_with_home(&server, home.path(), &["run", "--json", "hi"]);

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "the turn must survive the rejection: {stdout}"
    );
    let events: Vec<serde_json::Value> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("each line is one JSON event"))
        .collect();
    assert!(
        events.iter().any(|e| e["type"] == "notice"
            && e["text"]
                .as_str()
                .is_some_and(|m| m.contains("rejected `top_p`"))),
        "the drop is a notice event: {events:#?}"
    );
    assert_eq!(
        events.iter().filter(|e| e["type"] == "done").count(),
        1,
        "and the turn still ends exactly once: {events:#?}"
    );
    assert!(
        events.iter().all(|e| e["type"] != "error"),
        "a recovered rejection is not an error: {events:#?}"
    );
}

/// A 400 whose body says the context is too long must NOT be read as a rejected
/// parameter: overflow recovery is checked first, so this compacts and retries.
/// Both classifiers look at a 400 body, and getting the order wrong would drop
/// an innocent parameter and re-send the same oversized request.
#[test]
fn run_treats_a_400_overflow_as_overflow_not_a_rejected_parameter() {
    let server = MockServer::start(vec![
        Chat::StatusBody(
            400,
            r#"{"error":{"message":"This model's maximum context length is 8192 tokens"}}"#
                .to_string(),
        ),
        text_turn("after compaction"),
    ]);
    let home = tempfile::tempdir().expect("temp home");
    write_config_with(home.path(), &server.base_url(), "temperature = 0.7\n");
    let out = run_hrdr_with_home(&server, home.path(), &["run", "hi"]);

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("rejected `temperature`"),
        "an overflow must not be mistaken for a parameter rejection: {stderr:?}"
    );
    // A single-message history has nothing to compact, so the turn legitimately
    // fails here — what matters is that it failed as an overflow.
    let bodies = server.chat_bodies();
    assert!(
        bodies
            .first()
            .is_some_and(|body| body.get("temperature").is_some()),
        "and the parameter was never dropped: {bodies:#?}"
    );
}
