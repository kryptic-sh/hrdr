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

/// A `!command` runs detached — exactly the run `shell` with `background: true`
/// gets. It returns at once (the composer takes the next prompt), registers a
/// background panel row and the status count, and its output reaches the model
/// as one normal background delivery when it finishes. It is not a tool call:
/// no transcript tool block opens.
#[tokio::test]
async fn bang_command_runs_in_the_background_and_delivers_its_result_once() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    // A native status bar so the running count is part of the render, and a
    // reply per turn: the second prompt's turn, then the wake-up turn that
    // delivers the command's result.
    let mut h = Harness::build_with_ui(
        vec![
            MockReply::Text("first".to_string()),
            MockReply::Text("second".to_string()),
            MockReply::Text("third".to_string()),
        ],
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

    // The composer came back at once: a second prompt is typed and sent while
    // the command is still running, and it opens its own turn immediately.
    h.type_str("second prompt");
    assert_eq!(
        h.app.editor.content(),
        "second prompt",
        "the composer takes input while the command runs"
    );
    h.press(KeyCode::Enter);
    assert!(
        h.app.running(),
        "the second prompt started its own turn at once"
    );
    h.pump().await;

    // The command finishes on its own; whatever that turn delivered, the idle
    // wake delivers the rest.
    wait_for_background_entry(&h, id, "the !command never finished", |t| t.done).await;
    h.app.maybe_deliver_background();
    h.pump().await;

    // The result is a normal background delivery, and it lands exactly once.
    let delivery_prefix = format!("[Background task #{id} (");
    let messages = h.app.agent.try_lock().expect("idle").messages_owned();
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
        deliveries[0].contains(&label) && deliveries[0].contains("user-bg"),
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

    // The delivery is part of the conversation, so it is in the saved session:
    // a resume sees that the command ran and what it printed.
    h.save_drain().await;
    let id = h
        .app
        .state()
        .id
        .clone()
        .expect("the delivery turn autosaved a session");
    let loaded =
        hrdr_app::Session::load(&h.app.current_cwd(), &id, true).expect("session file written");
    assert!(
        loaded.state.transcript.iter().any(|e| matches!(
            &e.kind,
            EntryKind::Notice(t) if t.contains("user-bg")
        )) || loaded
            .state
            .messages
            .iter()
            .any(|m| m.content.as_deref().is_some_and(|c| c.contains("user-bg"))),
        "the command's result survives the resume, in the transcript or the history"
    );
}

/// A `!command` printing raw ESC sequences must not reach the terminal as a
/// live escape — the render sanitizer replaces control bytes with a visible
/// cell before they become buffer symbols. A `!command`'s output reaches the
/// screen through the background panel row and its `/background` detail popup,
/// so those are the surfaces that have to defuse it; without the sanitizer,
/// `\x1b[2J` (clear screen) or `\x1b[?25l` (hide cursor) would be written
/// straight through.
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
