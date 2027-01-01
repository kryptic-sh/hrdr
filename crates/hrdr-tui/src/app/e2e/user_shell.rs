//! `!` user shell commands: background run, output bounds and cancel.

use super::*;

/// Poll the shared background registry until `pred` holds for entry `id`.
///
/// A detached command's supervisor is a spawned task, so its entry flips to done
/// on its own schedule — the test waits for the state it is about rather than
/// sleeping a fixed time.
async fn wait_for_background_entry(
    h: &Harness,
    id: u64,
    what: &str,
    pred: impl Fn(&hrdr_tools::BackgroundTask) -> bool,
) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let hit = h
            .app
            .background_tasks
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.id == id)
            .is_some_and(&pred);
        if hit {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// How often `needle` occurs in `haystack`.
fn occurrences(haystack: &str, needle: &str) -> usize {
    haystack.matches(needle).count()
}

/// The registry ids of the background commands, oldest first.
fn command_ids(h: &Harness) -> Vec<u64> {
    h.app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .filter(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .map(|t| t.id)
        .collect()
}

/// How many messages of the saved session hold `needle`.
fn saved_notes(h: &Harness, needle: &str) -> usize {
    let id = h.app.state().id.clone().expect("a saved session");
    hrdr_app::Session::load(&h.app.current_cwd(), &id, true)
        .expect("session file written")
        .state
        .messages
        .iter()
        .filter(|m| m.content.as_deref().is_some_and(|c| c.contains(needle)))
        .count()
}

/// The delivered `!command` blocks in the transcript, as `(args, result, ok)`:
/// the shell tool entry the delivery writes, keyed by its `user-shell-` id.
fn user_shell_blocks(h: &Harness) -> Vec<(String, String, bool)> {
    h.app
        .transcript()
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::Tool {
                id,
                name,
                args,
                result,
                ok,
                done,
            } if name == "shell" && id.starts_with("user-shell-") && *done => {
                Some((args.clone(), result.clone(), *ok))
            }
            _ => None,
        })
        .collect()
}

/// A `!command` runs detached — exactly the run `shell` with `background: true`
/// gets. It returns at once (the composer takes the next prompt), registers a
/// background panel row and the status count, and its end starts no model
/// turn: the idle pass delivers the result itself, exactly once. It is not a
/// tool call of the model's, so no transcript block opens while it runs.
#[tokio::test]
async fn bang_command_runs_in_the_background_and_delivers_its_result_once() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    // A native status bar so the running count is part of the render. No
    // scripted replies: a `!command` must not reach the model at all.
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| ui.statusbar_renderer = Some("native".to_string()),
    )
    .await;

    h.type_str("!sleep 1; echo user-bg");
    h.press(KeyCode::Enter);
    assert!(!h.app.running(), "no model turn spawns for a !command");
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Tool { .. })),
        "a !command is not a tool call and opens no transcript block: {:?}",
        h.app
            .transcript()
            .iter()
            .map(|e| &e.kind)
            .collect::<Vec<_>>()
    );

    let (id, label) = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .map(|t| (t.id, t.label.clone()))
        .expect("the command registered a BackgroundKind::Command entry");
    assert_eq!(
        label, "shell: sleep 1; echo user-bg",
        "the label is the same `<type>: <preview>` a detached `shell` writes"
    );
    assert_eq!(
        h.app.running_background_commands(),
        1,
        "the status bar counts it as a running command"
    );
    let screen = h.render_h(50);
    assert!(
        screen.contains(&format!("#{id} {label}")),
        "the command has a background panel row:\n{screen}"
    );
    assert!(
        screen.contains(" bg 1 "),
        "the status bar shows the running count:\n{screen}"
    );

    // The composer came back at once: it takes input while the command runs.
    h.type_str("second prompt");
    assert_eq!(
        h.app.editor.content(),
        "second prompt",
        "the composer takes input while the command runs"
    );

    // The command finishes; the idle pass delivers it with no turn and no
    // model request of any kind.
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
    assert!(
        h.app.user_shell.is_some(),
        "the slot still holds the undelivered result, so a cancel can take it"
    );
    h.app.maybe_deliver_background();
    h.pump().await;
    assert_eq!(
        h._mock.request_count(),
        0,
        "a finished !command reaches no model request"
    );
    assert!(!h.app.running(), "and starts no turn of its own");
    assert!(
        h.app.user_shell.is_none(),
        "the slot clears once the result has landed"
    );

    // The result reached the conversation exactly once.
    let messages = h.app.agent.try_lock().expect("idle").messages_owned();
    let delivery_prefix = format!("(background command #{id})");
    let deliveries: Vec<&str> = messages
        .iter()
        .filter_map(|m| m.content.as_deref())
        .filter(|c| c.contains(&delivery_prefix))
        .collect();
    assert_eq!(
        deliveries.len(),
        1,
        "the completion is delivered to the agent exactly once: {deliveries:?}"
    );
    assert!(
        deliveries[0].contains("$ sleep 1; echo user-bg\nuser-bg\n"),
        "the delivery names the command and carries its output: {}",
        deliveries[0]
    );

    let (result, finished_at, delivered) = {
        let tasks = h.app.background_tasks.lock().unwrap();
        let t = tasks
            .iter()
            .find(|t| t.id == id)
            .expect("a finished command is retained for /background");
        (t.result.clone(), t.finished_at, t.delivered)
    };
    assert!(
        result.as_deref().is_some_and(|r| r.contains("user-bg")),
        "the entry carries the command's output: {result:?}"
    );
    assert!(
        finished_at.is_some(),
        "the completion stamped the entry's finish time"
    );
    assert!(delivered, "the entry is marked delivered");
}

/// A `!command` printing raw ESC sequences must not reach the terminal as a
/// live escape — the render sanitizer replaces control bytes with a visible
/// cell before they become buffer symbols. A `!command`'s output reaches the
/// screen through the background panel row, its `/background` detail popup and
/// (once delivered) the transcript block, so those are the surfaces that have
/// to defuse it; without the sanitizer, `\x1b[2J` (clear screen) or
/// `\x1b[?25l` (hide cursor) would be written straight through.
#[tokio::test]
async fn a_hostile_shell_outputs_esc_never_reaches_the_terminal_buffer() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    // `printf` is a bash builtin, so no external binary is needed.
    h.type_str(r"!printf 'esc:\x1b[2J\x1b[?25l done'");
    h.press(KeyCode::Enter);

    let id = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .map(|t| t.id)
        .expect("the command registered a background entry");
    // Wait for the output to reach the entry's live log and for the run to end,
    // so the assertions below read a settled log rather than a partial one.
    wait_for_background_entry(&h, id, "the command's output never streamed", |t| {
        t.log.contains("esc:")
    })
    .await;
    wait_for_background_entry(&h, id, "the command never finished", |t| t.done).await;

    // The panel row shows the log's last line while it runs.
    let screen = h.render_h(50);
    assert!(
        !screen.contains('\x1b'),
        "no raw ESC byte reaches the rendered panel: {screen:?}"
    );

    h.submit(&format!("/background {id}")).await;
    let popup = h.app.popup.as_ref().expect("the detail popup opened");
    assert!(
        popup.text.contains("esc:"),
        "the popup shows the command's log: {}",
        popup.text
    );
    let screen = h.render();
    assert!(
        screen.contains("esc:") && screen.contains("done"),
        "the output is on screen: {screen}"
    );
    assert!(
        !screen.contains('\x1b'),
        "no raw ESC byte reaches the rendered buffer: {screen:?}"
    );
    // The escape is defused, not deleted: the CSI body stays readable as text.
    assert!(
        screen.contains("·[2J") || screen.contains("·[?25l"),
        "the ESC is replaced by a visible cell: {screen:?}"
    );

    // The output also lands in the transcript now, so that surface has to
    // defuse it the same way.
    h.press(KeyCode::Esc);
    assert!(h.app.popup.is_none(), "Esc closes the detail popup");
    h.app.maybe_deliver_background();
    let blocks = user_shell_blocks(&h);
    assert_eq!(
        blocks.len(),
        1,
        "the hostile output reached the transcript: {blocks:?}"
    );
    assert!(
        blocks[0].1.contains("esc:"),
        "with its bytes intact for the sanitizer: {}",
        blocks[0].1
    );
    h.app.verbose = true;
    let screen = h.render();
    assert!(
        screen.contains("esc:") && screen.contains("done"),
        "the output is drawn in the transcript:\n{screen}"
    );
    assert!(
        !screen.contains('\x1b'),
        "no raw ESC reaches the buffer there either: {screen:?}"
    );
    assert!(
        screen.contains("·[2J") || screen.contains("·[?25l"),
        "the ESC is replaced by a visible cell in the transcript too: {screen:?}"
    );
}

/// `:!command` is the `!` shell escape under the ex-style prefix — vim
/// muscle memory types `:!git status` and means the shell, not a command
/// named `!`. It takes the exact `!` path: no model turn spawns, and the
/// command registers the same detached background run.
#[tokio::test]
async fn colon_bang_runs_the_same_user_shell_command() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.type_str(":!echo hello-from-colon-bang");
    h.press(KeyCode::Enter);
    assert!(!h.app.running(), "no model turn spawns for a :!command");

    let (id, label) = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .map(|t| (t.id, t.label.clone()))
        .expect("the :!command registered a background entry");
    assert_eq!(label, "shell: echo hello-from-colon-bang", "{label}");
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Tool { .. })),
        "no transcript tool block opens"
    );

    wait_for_background_entry(&h, id, "the :!command never finished", |t| t.done).await;
    let result = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.id == id)
        .and_then(|t| t.result.clone())
        .expect("the entry carries its result");
    assert!(
        result.contains("hello-from-colon-bang"),
        "the command's output is the entry's result: {result}"
    );
}

/// A second `!command` typed while one is already running is refused before
/// anything is registered: no panel row, no delivery owed, no transcript
/// artifact — the slot frees when the first one finishes.
#[tokio::test]
async fn a_second_bang_command_while_one_runs_leaves_no_phantom_block() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    // A command that stays alive long enough for a second submission.
    h.type_str("!sleep 2");
    h.press(KeyCode::Enter);
    let first = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .map(|t| t.id)
        .expect("the first !command registered an entry");
    // The second !command is refused, with no registry artifact.
    h.type_str("!echo hi");
    h.press(KeyCode::Enter);
    let commands = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .filter(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .count();
    assert_eq!(
        commands, 1,
        "the rejected command must not register a second entry"
    );
    assert!(
        h.app
            .toasts
            .last_body()
            .is_some_and(|t| t.contains("already running")),
        "the refusal message is shown"
    );
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Tool { .. })),
        "neither command opened a transcript tool block"
    );

    // Once the first finishes, the slot frees and a new command is accepted.
    wait_for_background_entry(&h, first, "the first !command never finished", |t| t.done).await;
    h.type_str("!echo after");
    h.press(KeyCode::Enter);
    let accepted = h.app.background_tasks.lock().unwrap().iter().any(|t| {
        t.kind == hrdr_tools::BackgroundKind::Command
            && t.id != first
            && t.label == "shell: echo after"
    });
    assert!(accepted, "a new !command is accepted once the slot is free");
}

/// Two `!command`s queued behind a turn run one after the other: the second is
/// not refused when the first starts, and starts itself when the first ends.
#[tokio::test]
async fn two_queued_bang_commands_run_one_after_the_other() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let labels = |h: &Harness| -> Vec<String> {
        h.app
            .background_tasks
            .lock()
            .unwrap()
            .iter()
            .filter(|t| t.kind == hrdr_tools::BackgroundKind::Command)
            .map(|t| t.label.clone())
            .collect()
    };
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.app.editor.set_content("!sleep 1\n!echo second-escape");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.queued_commands(), 2, "both escapes wait on the queue");
    assert!(
        labels(&h).is_empty(),
        "neither ran while the turn was in flight"
    );

    // The turn ends: the first runs, and the second keeps its place behind it.
    h.app.registry.end_turn(hrdr_agent::MAIN_KEY);
    h.app.run_due_input();
    assert_eq!(labels(&h), ["shell: sleep 1"], "the first escape started");
    assert_eq!(
        h.app.queued_commands(),
        1,
        "the second is still queued, not refused and lost"
    );

    let first = command_ids(&h)[0];
    wait_for_background_entry(&h, first, "the first escape never finished", |t| t.done).await;

    // The idle pass sees the slot free and runs what was queued behind it.
    h.app.start_due_turns(std::time::Instant::now());
    assert_eq!(
        labels(&h),
        ["shell: sleep 1", "shell: echo second-escape"],
        "the second escape started once the first ended"
    );
    assert_eq!(h.app.queued_commands(), 0, "nothing is left queued");
    assert!(!h.app.running(), "neither escape starts a model turn");
}

/// **`!command` runs as the user, with no OS confinement — and nothing else does.**
///
/// The relief valve the whole design now leans on. With escalation removed this is
/// the only way to run something the sandbox would refuse, so a refactor that
/// routed the bang path through `sandboxed_shell_command` "for consistency" would
/// delete the last way out and no other test would notice.
///
/// Proved as a property of the real backend rather than by inspecting a flag: the
/// session runs in `read` mode, where an *agent's* shell may write only inside its
/// private cache/temp root (never the working directory), and the probe is a write
/// into the working directory. Unconfined, it lands. Confined — under Landlock or
/// Seatbelt alike, since `read` grants no writable root covering the working
/// directory on any of them — it would die on EROFS/EACCES. Read mode rather than a
/// path outside the roots on purpose: in `write` mode `env::temp_dir()` is
/// writable, and every path a test can write to lives under it.
///
/// Unix-only: Windows `read` mode confines by re-executing
/// `std::env::current_exe()`, which inside this test binary is the test harness —
/// a regression here would hand libtest the wrapper's argv and wedge the job
/// instead of failing it. `apps/hrdr/tests/sandbox_windows.rs` covers that backend
/// against the real binary.
#[cfg(unix)]
#[tokio::test]
async fn a_bang_command_runs_unsandboxed() {
    let _data_home = isolated_data_home();
    let mut h = Harness::read_only_sandbox().await;
    // The confinement is real for the agent: no writable root covers its cwd.
    {
        let agent = h.app.agent.try_lock().expect("idle");
        let policy = agent.sandbox_policy();
        let cwd = hrdr_tools::canonicalize_nearest(h._tmp.path());
        assert!(
            policy.project_writable_roots().is_empty()
                && policy.writable_roots == policy.cache_roots
                && policy.writable_roots.iter().all(|r| !r.starts_with(&cwd)),
            "read mode must grant no writable root under the working directory, or this proves nothing"
        );
    }

    let probe = h._tmp.path().join("bang-ran-as-the-user");
    h.type_str(&format!("!touch {}", probe.display()));
    h.press(KeyCode::Enter);

    let id = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .map(|t| t.id)
        .expect("the command registered a background entry");
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;

    assert!(
        probe.exists(),
        "the user's own command must not be confined — it wrote nothing:\n{}",
        h.render()
    );
}

/// A `!command` that dumps far more than the result cap must not grow memory to
/// match: the entry's live log stays inside its ring, the pipes are drained for
/// the whole run (so nothing backs up and deadlocks), and the settled result
/// stays bounded while the complete output sits in the spool.
#[tokio::test]
async fn bang_command_output_is_bounded_and_spooled_exactly() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    // Keep the payload well past both output caps, but use larger records so
    // the test spends its budget draining output rather than rendering events.
    const LINE_BYTES: usize = 1023;
    const RECORDS: usize = 2048;
    let line = "x".repeat(LINE_BYTES);
    let payload = format!("{line}\n").repeat(RECORDS);
    let command = match hrdr_tools::Shell::detect().expect("user shell already checked") {
        hrdr_tools::Shell::Bash | hrdr_tools::Shell::Posix => {
            format!("!yes {line} | head -n {RECORDS}")
        }
        hrdr_tools::Shell::PowerShell => {
            format!("![Console]::Write((('{line}' + [char]10) * {RECORDS}))")
        }
    };
    h.type_str(&command);
    h.press(KeyCode::Enter);
    assert!(h.app.user_shell.is_some(), "the command is tracked");

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let done = h
            .app
            .background_tasks
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.kind == hrdr_tools::BackgroundKind::Command && t.done);
        if done {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the command never finished — the pipes may have backed up and deadlocked"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let (id, log_len, result) = {
        let tasks = h.app.background_tasks.lock().unwrap();
        let t = tasks
            .iter()
            .find(|t| t.kind == hrdr_tools::BackgroundKind::Command)
            .expect("the command's entry");
        (
            t.id,
            t.log.len(),
            t.result.clone().expect("the command finished"),
        )
    };
    // `COMMAND_LOG_MAX_BYTES` in hrdr-tools: the ring the live log is kept in.
    assert!(
        log_len <= 64 * 1024,
        "the live log is ring-bounded, not the whole {}-byte output: {log_len} bytes",
        payload.len()
    );
    assert!(
        result.len() < 32_000,
        "the reported result is bounded: {} bytes",
        result.len()
    );
    assert!(
        result.contains("[exit status: 0]"),
        "the result is the run's own report, not an empty body: {result:?}"
    );
    assert!(log_len > 0, "the live log streamed the output");
    // The run spilled its full output to one spool file under the tool output
    // dir; the report itself is the bounded head/tail view with the spool
    // pointer intact.
    let spools: Vec<_> = std::fs::read_dir(hrdr_tools::tool_output_dir())
        .expect("output spool directory exists")
        .map(|entry| entry.expect("read output spool entry"))
        .collect();
    assert_eq!(
        spools.len(),
        1,
        "the run wrote exactly one output spool (#{id})"
    );
    let spool_path = spools[0].path();
    let expected_pointer = format!("saved to {}", hrdr_tools::display_path(&spool_path, true));
    assert!(
        result.contains("full output (") && result.contains(&expected_pointer),
        "the delivered result keeps the spool pointer {expected_pointer:?}: {result:?}"
    );
    let saved = std::fs::read(&spool_path).expect("read complete output spool");
    assert_eq!(
        saved.len(),
        payload.len(),
        "all generated bytes were drained"
    );
    assert_eq!(
        saved.iter().filter(|&&byte| byte == b'\n').count(),
        RECORDS,
        "all generated records reached the spool"
    );
    assert!(
        saved == payload.as_bytes(),
        "the spool preserves exact output"
    );

    // The user's copy says where the rest is, without the model's advice.
    h.app.maybe_deliver_background();
    let blocks = user_shell_blocks(&h);
    assert_eq!(blocks.len(), 1, "one block");
    let visible = &blocks[0].1;
    assert!(
        visible.contains("full output (") && visible.contains(&expected_pointer),
        "the block says where the full output is: {visible:?}"
    );
    assert!(
        !visible.contains(hrdr_tools::OVERFLOW_READ_HINT),
        "without the model's advice on reading it: {visible:?}"
    );
}

/// A double Esc cancels a running `!command`: its background entry is marked
/// cancelled (so the result is never delivered), its supervisor kills the child,
/// the cancellation note commits to history, and the slot frees for the next
/// command.
#[tokio::test]
async fn esc_cancels_a_running_user_shell_command() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.type_str("!sleep 30");
    h.press(KeyCode::Enter);
    assert!(h.app.user_shell.is_some(), "the command is tracked");
    let id = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .map(|t| t.id)
        .expect("the command registered a background entry");

    h.press(KeyCode::Esc);
    assert!(h.app.user_shell.is_some(), "the first Esc only arms");
    h.press(KeyCode::Esc);
    assert!(
        h.app.user_shell.is_none(),
        "the second Esc cleared the slot"
    );
    let cancelled = {
        let tasks = h.app.background_tasks.lock().unwrap();
        let t = tasks.iter().find(|t| t.id == id).expect("the entry");
        (t.cancelled, t.finished_at.is_some(), t.result.clone())
    };
    assert!(cancelled.0, "the entry is marked cancelled");
    assert!(cancelled.1, "the cancel stamped its finish time");
    assert!(
        cancelled.2.is_none(),
        "a cancelled command never settles a result to deliver: {:?}",
        cancelled.2
    );
    // Cancelling still autosaves the session (the old path reserved an id up
    // front; the detached path mints it on the autosave instead).
    h.app.autosave();
    h.app.await_saves().await.expect("saves should succeed");
    assert!(
        h.app.state().id.is_some(),
        "a cancelled !command still leaves a saved session"
    );
    let noted = h.app.agent.try_lock().is_some_and(|a| {
        a.messages_owned().iter().any(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.contains("cancelled"))
        })
    });
    assert!(noted, "the cancellation note landed with the cancel");

    // The slot is free: a new command runs fine.
    h.type_str("!echo after-cancel");
    h.press(KeyCode::Enter);
    assert!(h.app.user_shell.is_some(), "a new command is accepted");
}

/// The transcript shows a finished `!command` as a shell block: the
/// `$ command` line, then the output — and none of the framing that travels
/// with the model's copy (the untrusted-content envelope, the
/// `[Background task …]` header, the arrival reminder, the overflow pointer,
/// the clean-exit status).
#[tokio::test]
async fn the_transcript_shows_the_output_without_wrapper_text() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.type_str("!echo block-out");
    h.press(KeyCode::Enter);
    let id = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .map(|t| t.id)
        .expect("the command registered an entry");
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
    h.app.maybe_deliver_background();

    let blocks = user_shell_blocks(&h);
    assert_eq!(
        blocks.len(),
        1,
        "one transcript block for the command: {blocks:?}"
    );
    let (args, visible, ok) = &blocks[0];
    assert!(
        args.contains("$ echo block-out"),
        "the block shows the `$ command` line: {args}"
    );
    assert!(
        visible.contains("block-out"),
        "the block shows the output: {visible}"
    );
    for model_text in [
        "<untrusted-content",
        "delimited by the untrusted-content",
        "I ran this in the shell",
        "[exit status: 0]",
    ] {
        assert!(
            !visible.contains(model_text),
            "the user's copy carries no {model_text:?}: {visible}"
        );
    }
    assert!(ok, "a clean exit reads as success");

    // The output stands in the transcript: nothing to open, no `/verbose`.
    let screen = h.render_h(60);
    assert!(
        screen.contains("block-out"),
        "the output is on screen:\n{screen}"
    );
    assert!(
        screen.contains("$ echo block-out"),
        "the command line is on screen:\n{screen}"
    );
}

/// A failed `!command`'s block keeps the failure's exit code: the block reads
/// as a failure, the code is in the output the user sees, and the model's copy
/// states it too.
#[tokio::test]
async fn a_failed_bang_commands_block_carries_its_exit_code() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.type_str("!echo failing-out; exit 3");
    h.press(KeyCode::Enter);
    let id = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .map(|t| t.id)
        .expect("the command registered an entry");
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
    h.app.maybe_deliver_background();

    let blocks = user_shell_blocks(&h);
    assert_eq!(blocks.len(), 1, "one transcript block: {blocks:?}");
    let (args, visible, ok) = &blocks[0];
    assert!(!ok, "a non-zero exit reads as a failure: {args}");
    assert!(
        visible.contains("failing-out"),
        "the block shows the output: {visible}"
    );
    assert!(
        visible.contains("[exit status: 3]"),
        "the failure's exit code is in the block: {visible}"
    );

    let messages = h.app.agent.try_lock().expect("idle").messages_owned();
    let note = messages
        .iter()
        .filter_map(|m| m.content.as_deref())
        .find(|c| c.contains(&format!("(background command #{id})")))
        .expect("the result was delivered to the model");
    assert!(
        note.contains("[exit status: 3]"),
        "the model's copy states the exit code too: {note}"
    );
}

/// The output rides along with the user's next message: that request holds it
/// exactly once — the history note the delivery pushed — while the turn that
/// ran before the delivery carried none of it.
#[tokio::test]
async fn the_next_messages_request_holds_the_output_once() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![
        MockReply::Text("first".to_string()),
        MockReply::Text("second".to_string()),
    ])
    .await;

    // The quotes keep the command line itself from matching the output.
    h.type_str("!sleep 1; echo req'-'out");
    h.press(KeyCode::Enter);
    // The composer takes a prompt while the command runs, and that prompt
    // opens its own turn at once — a turn whose requests must not carry an
    // output that has not been delivered yet.
    h.type_str("second prompt");
    h.press(KeyCode::Enter);
    assert!(
        h.app.running(),
        "the second prompt started its own turn at once"
    );
    h.pump().await;

    let id = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .map(|t| t.id)
        .expect("the command registered an entry");
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
    h.app.maybe_deliver_background();

    h.type_str("third prompt");
    h.press(KeyCode::Enter);
    h.pump().await;

    let bodies = h._mock.bodies();
    assert_eq!(
        bodies.len(),
        2,
        "the two prompts — and no request for the command itself: {}",
        h._mock.request_count()
    );
    assert_eq!(
        occurrences(&bodies[0], "req-out"),
        0,
        "the turn that ran before the delivery carries no output: {}",
        bodies[0]
    );
    assert_eq!(
        occurrences(&bodies[1], "req-out"),
        1,
        "the next message's request holds the output exactly once: {}",
        bodies[1]
    );
    assert!(
        bodies[1].contains("I ran this in the shell myself"),
        "the model reads that the user ran it: {}",
        bodies[1]
    );
    assert!(
        !bodies[1].contains("may have been mid-task"),
        "without the reminder a mid-turn delivery carries: {}",
        bodies[1]
    );
}

/// A command that ends while a turn runs is delivered when that turn is over:
/// neither the idle pass mid-turn nor the turn's own `drain_background` takes
/// the row, and the idle pass after the turn does — exactly once.
#[tokio::test]
async fn a_bang_command_that_ends_during_a_turn_is_delivered_when_it_is_over() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "slow_marker".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("after".to_string()),
    ])
    .await;
    let marker = h._tmp.path().join("user-shell-during-turn");
    assert!(
        h.app
            .agent
            .lock()
            .await
            .register_tool(Arc::new(SlowMarkerTool {
                marker,
                delay: std::time::Duration::from_secs(3),
            })),
        "the test tool is registered on the main agent"
    );

    h.type_str("!sleep 1; echo during-turn");
    h.press(KeyCode::Enter);
    h.type_str("slow turn");
    h.press(KeyCode::Enter);
    h.await_tool_start("slow_marker").await;
    assert!(h.app.running(), "the turn is in flight");

    let id = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .map(|t| t.id)
        .expect("the command registered an entry");
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
    assert!(
        h.app.running(),
        "the command ended while the turn was still running"
    );

    // Nothing is delivered while the turn runs.
    h.app.maybe_deliver_background();
    {
        let tasks = h.app.background_tasks.lock().unwrap();
        let t = tasks.iter().find(|t| t.id == id).expect("the entry");
        assert!(!t.delivered, "not delivered while a turn runs");
    }
    assert!(
        user_shell_blocks(&h).is_empty(),
        "no transcript block mid-turn"
    );
    // The turn runs its post-tool request — where `drain_background` runs —
    // and ends. The user command must still be untouched.
    h.pump().await;
    {
        let tasks = h.app.background_tasks.lock().unwrap();
        let t = tasks.iter().find(|t| t.id == id).expect("the entry");
        assert!(
            !t.delivered,
            "the turn's drain_background leaves the user command alone"
        );
    }
    assert!(
        user_shell_blocks(&h).is_empty(),
        "still no block after the turn"
    );

    h.app.maybe_deliver_background();
    assert_eq!(
        user_shell_blocks(&h).len(),
        1,
        "delivered once the turn is over"
    );
    let messages = h.app.agent.try_lock().expect("idle").messages_owned();
    assert!(
        messages.iter().any(|m| m
            .content
            .as_deref()
            .is_some_and(|c| c.contains("during-turn"))),
        "the note is in the history after the turn"
    );
}

/// Several `!command`s one after another before the next message: each gets
/// its own block, in the order it ran, and the conversation holds all of them
/// for the next message — with no model turn for any of them.
#[tokio::test]
async fn two_bang_commands_each_get_their_block_and_the_model_gets_both() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.type_str("!echo first-cmd");
    h.press(KeyCode::Enter);
    let first = command_ids(&h)[0];
    wait_for_background_entry(&h, first, "the first !command never finished", |t| t.done).await;

    // The slot frees when the first has finished, so the second is accepted
    // while its result is still undelivered.
    h.type_str("!echo second-cmd");
    h.press(KeyCode::Enter);
    let ids = command_ids(&h);
    assert_eq!(ids.len(), 2, "both commands registered: {ids:?}");
    let second = ids[1];
    wait_for_background_entry(&h, second, "the second !command never finished", |t| t.done).await;

    h.app.maybe_deliver_background();
    assert_eq!(
        h._mock.request_count(),
        0,
        "neither command starts a model turn"
    );

    let blocks = user_shell_blocks(&h);
    assert_eq!(blocks.len(), 2, "each command has its block: {blocks:?}");
    assert!(
        blocks[0].0.contains("$ echo first-cmd"),
        "the first block is the first command: {}",
        blocks[0].0
    );
    assert!(
        blocks[1].0.contains("$ echo second-cmd"),
        "the second block is the second command: {}",
        blocks[1].0
    );
    assert!(
        blocks[0].1.contains("first-cmd") && blocks[1].1.contains("second-cmd"),
        "each block carries its own output: {blocks:?}"
    );

    let messages = h.app.agent.try_lock().expect("idle").messages_owned();
    for needle in ["first-cmd", "second-cmd"] {
        let notes = messages
            .iter()
            .filter(|m| m.content.as_deref().is_some_and(|c| c.contains(needle)))
            .count();
        assert_eq!(notes, 1, "the model gets `{needle}` exactly once");
    }
}

/// A delivered `!command` is in the saved session exactly once: a resume
/// finds the transcript block and the history note, and no row survives that
/// could deliver the result a second time.
#[tokio::test]
async fn a_delivered_bang_command_is_in_the_resumed_session_exactly_once() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.type_str("!echo resume-out");
    h.press(KeyCode::Enter);
    let id = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .map(|t| t.id)
        .expect("the command registered an entry");
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
    h.app.maybe_deliver_background();
    assert_eq!(user_shell_blocks(&h).len(), 1, "delivered before the save");

    h.save_drain().await;
    let session_id = h
        .app
        .state()
        .id
        .clone()
        .expect("the delivery saved a session");
    let loaded = hrdr_app::Session::load(&h.app.current_cwd(), &session_id, true)
        .expect("session file written");

    let blocks: Vec<&Entry> = loaded
        .state
        .transcript
        .iter()
        .filter(|e| {
            matches!(&e.kind, EntryKind::Tool { id, name, .. }
                if name == "shell" && id.starts_with("user-shell-"))
        })
        .collect();
    assert_eq!(
        blocks.len(),
        1,
        "the block is in the saved transcript: {:?}",
        loaded.state.transcript
    );
    match &blocks[0].kind {
        EntryKind::Tool { result, .. } => {
            assert!(result.contains("resume-out"), "with its output: {result}")
        }
        other => panic!("not a tool block: {other:?}"),
    }
    let noted = loaded
        .state
        .messages
        .iter()
        .filter(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.contains("resume-out"))
        })
        .count();
    assert_eq!(noted, 1, "the note is in the saved history exactly once");
    assert!(
        !loaded
            .state
            .active_background_tasks
            .iter()
            .any(|t| t.id == id),
        "no row survives that could deliver the result again"
    );
}

/// A `!command` that finished but was never delivered can still be cancelled —
/// the hub's cancel at the moment it ends — and the output then never lands:
/// no block, no note, no request.
#[tokio::test]
async fn a_finished_bang_command_can_be_discarded_and_never_delivers() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.type_str("!echo discard-out");
    h.press(KeyCode::Enter);
    let id = h
        .app
        .background_tasks
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.kind == hrdr_tools::BackgroundKind::Command)
        .map(|t| t.id)
        .expect("the command registered an entry");
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
    assert!(
        h.app.user_shell.is_some(),
        "the slot still holds the undelivered result"
    );

    let outcome = h.app.cancel_user_shell();
    assert!(
        matches!(
            outcome,
            super::super::UserShellCancelOutcome::FinishedDiscarded
        ),
        "the cancel discards the finished result"
    );
    h.app.maybe_deliver_background();
    assert_eq!(h._mock.request_count(), 0, "no model turn either way");
    assert!(
        user_shell_blocks(&h).is_empty(),
        "a discarded result never reaches the transcript"
    );
    let delivery_prefix = format!("(background command #{id})");
    let messages = h.app.agent.try_lock().expect("idle").messages_owned();
    assert!(
        !messages.iter().any(|m| m
            .content
            .as_deref()
            .is_some_and(|c| c.contains(&delivery_prefix))),
        "nor the conversation"
    );
}

/// Output that only looks like the report's own lines stays the output: the
/// status comes from the run, not from the text.
#[tokio::test]
async fn output_that_mimics_the_report_is_shown_as_printed() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.type_str(
        "!echo '… [output truncated — mine'; echo '… [full output (mine'; echo '[exit status: 0]'",
    );
    h.press(KeyCode::Enter);
    let id = command_ids(&h)[0];
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
    h.app.maybe_deliver_background();
    assert_eq!(
        user_shell_blocks(&h)[0].1,
        "… [output truncated — mine\n… [full output (mine\n[exit status: 0]\n",
        "every line the command printed, and only those"
    );

    h.type_str("!echo '[exit status: 0]'; exit 3");
    h.press(KeyCode::Enter);
    let id = command_ids(&h)[1];
    wait_for_background_entry(&h, id, "the second !command never finished", |t| t.done).await;
    h.app.maybe_deliver_background();
    let blocks = user_shell_blocks(&h);
    assert!(!blocks[1].2, "a failed run reads as one: {blocks:?}");
}

/// A prompt sent before the idle pass ran still carries the output.
#[tokio::test]
async fn a_prompt_sent_before_the_idle_pass_carries_the_output() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("ok".to_string())]).await;
    h.type_str("!echo early'-'out");
    h.press(KeyCode::Enter);
    let id = command_ids(&h)[0];
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
    h.type_str("what did it say");
    h.press(KeyCode::Enter);
    h.pump().await;
    assert_eq!(occurrences(&h._mock.bodies()[0], "early-out"), 1);
}

/// `/new` and `/resume` leave the conversation a `!command` belongs to: a
/// finished one and a running one are both dropped with it.
#[tokio::test]
async fn a_bang_command_never_lands_in_another_session() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.type_str("!echo kept-session");
    h.press(KeyCode::Enter);
    let id = command_ids(&h)[0];
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
    h.app.maybe_deliver_background();
    h.save_drain().await;
    let first = h.app.state().id.clone().expect("saved");

    for leave in ["/new".to_string(), format!("/resume {first}")] {
        // Finished, not delivered yet.
        h.submit("/new").await;
        h.type_str("!echo leak'-'out");
        h.press(KeyCode::Enter);
        let id = *command_ids(&h).last().expect("registered");
        wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
        h.submit(&leave).await;
        h.app.maybe_deliver_background();

        // Still running.
        h.submit("/new").await;
        h.type_str("!sleep 30; echo leak'-'out");
        h.press(KeyCode::Enter);
        let id = *command_ids(&h).last().expect("registered");
        h.submit(&leave).await;
        let stopped = h
            .app
            .background_tasks
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.id == id)
            .is_none_or(|t| t.cancelled);
        assert!(stopped, "{leave} stops the running command");
        h.app.maybe_deliver_background();

        assert!(h.app.user_shell.is_none(), "{leave} frees the slot");
        let landed = user_shell_blocks(&h)
            .iter()
            .any(|(_, result, _)| result.contains("leak-out"));
        assert!(!landed, "{leave}: no block in the other session");
        let messages = h.app.agent.try_lock().expect("idle").messages_owned();
        assert!(
            !messages
                .iter()
                .any(|m| m.content.as_deref().is_some_and(|c| c.contains("leak-out"))),
            "{leave}: nothing in the other history"
        );
    }
}

/// `/new` while the agent is held queues its clear, so the old registry rows are
/// still there when the idle pass runs.
#[tokio::test]
async fn a_queued_clear_takes_the_finished_bang_command_with_it() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.type_str("!echo leak'-'out");
    h.press(KeyCode::Enter);
    let id = command_ids(&h)[0];
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.type_str("/new");
    h.press(KeyCode::Enter);
    h.app.maybe_deliver_background();
    drop(guard);
    assert!(
        user_shell_blocks(&h).is_empty(),
        "no block in the new session"
    );
    let messages = h.app.agent.lock().await.messages_owned();
    assert!(
        !messages
            .iter()
            .any(|m| m.content.as_deref().is_some_and(|c| c.contains("leak-out"))),
        "nothing in the new history"
    );
}

/// A result still undelivered at quit is delivered into the saved session.
#[tokio::test]
async fn quitting_saves_a_finished_bang_commands_output() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.type_str("!echo quit'-'out");
    h.press(KeyCode::Enter);
    let id = command_ids(&h)[0];
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
    h.app
        .save_on_graceful_exit()
        .await
        .expect("the exit save succeeds");
    assert_eq!(saved_notes(&h, "quit-out"), 1);
}

/// With the agent held (an MCP server connecting at startup), the note is
/// queued; the session is saved again once it has landed.
#[tokio::test]
async fn a_note_queued_behind_the_agent_lock_is_still_saved() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.type_str("!echo held'-'out");
    h.press(KeyCode::Enter);
    let id = command_ids(&h)[0];
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app.maybe_deliver_background();
    drop(guard);
    h.app.maybe_deliver_background();
    h.save_drain().await;
    assert_eq!(saved_notes(&h, "held-out"), 1);
}

/// The delivered block is no turn's work: it starts no inference clock, so
/// nothing is left redrawing an idle screen.
#[tokio::test]
async fn a_delivery_leaves_the_session_idle() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.type_str("!echo idle-out");
    h.press(KeyCode::Enter);
    let id = command_ids(&h)[0];
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
    h.app.maybe_deliver_background();
    assert_eq!(user_shell_blocks(&h).len(), 1, "delivered");
    let turn = h
        .app
        .registry
        .turn(hrdr_agent::MAIN_KEY)
        .expect("the main agent");
    assert!(!turn.inferring(), "no inference clock runs");
    assert_eq!(h.app.tick_rate(), super::super::activity::TickRate::Off);
}

/// A startup resume still loading owns where the result belongs.
#[tokio::test]
async fn a_delivery_waits_for_the_startup_resume() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.type_str("!echo early-out");
    h.press(KeyCode::Enter);
    let id = command_ids(&h)[0];
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
    h.app.pending_auto_resume = true;
    h.app.maybe_deliver_background();
    assert!(user_shell_blocks(&h).is_empty(), "held");
    assert!(h.app.state().id.is_none(), "no session is minted for it");
    h.app.pending_auto_resume = false;
    h.app.maybe_deliver_background();
    assert_eq!(user_shell_blocks(&h).len(), 1, "then delivered");
}

/// At quit a resume still pending will not happen, so what it was holding back
/// is delivered and saved.
#[tokio::test]
async fn quitting_under_a_pending_resume_saves_the_held_output() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    for jail_question in [false, true] {
        let mut h = Harness::new(vec![]).await;
        h.type_str("!echo quit'-'out");
        h.press(KeyCode::Enter);
        let id = command_ids(&h)[0];
        wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
        if jail_question {
            h.app.pending_jailed_resume = Some(crate::app::types::PendingJailedResume::Fork {
                source_id: "other".to_string(),
                path: h.app.dir_cwd.join("other.json"),
            });
        } else {
            h.app.pending_auto_resume = true;
        }
        h.app.save_on_graceful_exit().await.expect("saves succeed");
        assert_eq!(saved_notes(&h, "quit-out"), 1, "{jail_question}");
    }
}

/// Jailing the session replaces its registry, so its `!command`s are stopped or
/// dropped, and each is named.
#[tokio::test]
async fn jailing_the_session_names_the_commands_it_drops() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.type_str("!echo jailed-out");
    h.press(KeyCode::Enter);
    let id = command_ids(&h)[0];
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
    h.type_str("!sleep 30");
    h.press(KeyCode::Enter);
    h.app.force_jail_agent().expect("force jail succeeds");
    let toasts: Vec<String> = h.app.toasts.history().map(|t| t.display_body()).collect();
    for said in [
        "dropped the output of `echo jailed-out`",
        "stopped `sleep 30`",
    ] {
        assert!(
            toasts.iter().any(|t| t.contains(said)),
            "{said}: {toasts:?}"
        );
    }
}

/// `/init` right after a command: the model reads the output, then the
/// instruction.
#[tokio::test]
async fn a_hidden_prompt_follows_the_output_it_came_after() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("done".to_string())]).await;
    h.type_str("!echo init-out");
    h.press(KeyCode::Enter);
    let id = command_ids(&h)[0];
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
    h.submit("/init").await;
    h.pump().await;
    let messages = h.app.agent.try_lock().expect("idle").messages_owned();
    assert!(
        messages[1]
            .content
            .as_deref()
            .is_some_and(|c| c.contains("init-out")),
        "the output comes first: {:?}",
        messages[1].content
    );
}

/// The turn that delivers on its way up saves the message that opened it, and
/// that save is not replaced by a history which does not hold it yet.
#[tokio::test]
async fn delivering_at_turn_launch_keeps_the_saved_message() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("ok".to_string())]).await;
    h.type_str("!echo kept'-'out");
    h.press(KeyCode::Enter);
    let id = command_ids(&h)[0];
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
    h.type_str("the first message");
    h.press(KeyCode::Enter);
    h.app.await_saves().await.expect("saves succeed");
    assert_eq!(saved_notes(&h, "the first message"), 1);
    h.pump().await;
}

/// A background command started by the *model* still wakes the idle session —
/// only the user's own `!command` is delivered without a turn.
#[tokio::test]
async fn a_model_background_command_still_wakes_the_model() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 41,
            kind: hrdr_tools::BackgroundKind::Command,
            label: "shell: echo model-bg".to_string(),
            done: true,
            result: Some("model-bg output\n[exit status: 0]".to_string()),
            finished_at: Some(std::time::SystemTime::now()),
            ..Default::default()
        });
    h.app.maybe_deliver_background();
    assert!(
        h.app.running(),
        "a model background command still wakes the model"
    );
    h.pump().await;
    let messages = h.app.agent.try_lock().expect("idle").messages_owned();
    assert!(
        messages.iter().any(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.contains("[Background task #41 ("))
        }),
        "and its result is delivered to the model"
    );
}
