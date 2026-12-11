//! The custom `statusline_command`: the document it receives on stdin and the
//! line it paints in place of the built-in bar.

use super::*;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// The last painted row that has text — where the status bar's content sits.
fn status_row(rendered: &str) -> &str {
    rendered
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
}

/// Write an executable shell script into `dir`.
#[cfg(unix)]
fn script(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
    let path = dir.join("statusline.sh");
    std::fs::write(&path, body).expect("the script is written");
    let mut perms = std::fs::metadata(&path)
        .expect("the script is stat-able")
        .permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).expect("the script is executable");
    path
}

/// Under the vim engine the payload reports the editor's mode; the plain engine
/// reports `null` (asserted by the main test).
#[cfg(unix)]
#[tokio::test]
async fn the_payload_reports_the_vim_mode_when_the_engine_is_active() {
    let _data_home = isolated_data_home();
    let dir = tempfile::tempdir().expect("a temp dir");
    let payload_path = dir.path().join("payload.json");
    let path = script(
        dir.path(),
        &format!(
            "#!/bin/sh\ncat > '{}'\nprintf 'vim line'\n",
            payload_path.display()
        ),
    );
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        move |ui| {
            ui.statusline_command = Some(path.display().to_string());
            ui.statusline_interval_secs = 0;
            ui.vim_mode = true;
        },
    )
    .await;
    h.render();
    h.wait_for("the status line", |msg| {
        matches!(msg, TurnMsg::StatusLine(..))
    })
    .await;
    let payload =
        std::fs::read_to_string(&payload_path).expect("the command was handed the payload");
    let v: serde_json::Value = serde_json::from_str(&payload).expect("valid JSON");
    assert_eq!(
        v["vim_mode"], "normal",
        "the active engine's mode: {payload}"
    );
}

/// A configured command paints its own line, and the JSON it is handed describes
/// the session: `product` marks the document, and `dir` is the absolute working
/// directory (not the `~`-collapsed display form the bar shows).
#[cfg(unix)]
#[tokio::test]
async fn a_status_line_command_replaces_the_native_bar_and_receives_the_payload() {
    let _data_home = isolated_data_home();
    let dir = tempfile::tempdir().expect("a temp dir");
    let payload_path = dir.path().join("payload.json");
    let path = script(
        dir.path(),
        &format!(
            "#!/bin/sh\ncat > '{}'\nprintf '\\033[1;35mcustom status line\\033[0m'\n",
            payload_path.display()
        ),
    );

    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        move |ui| {
            ui.statusline_command = Some(path.display().to_string());
            ui.statusline_interval_secs = 0;
        },
    )
    .await;

    // Until the first line lands, the built-in bar is what draws.
    let native = h.render().to_string();
    let native_row = status_row(&native).trim().to_string();
    assert!(
        native_row.contains("test-model"),
        "start-up paints the native bar, model included:\n{native}"
    );

    // The frame asked the command, and its line arrives over the turn channel.
    h.wait_for("the status line", |msg| {
        matches!(msg, TurnMsg::StatusLine(..))
    })
    .await;

    let painted = h.render();
    assert_eq!(
        status_row(&painted).trim(),
        "custom status line",
        "the command's line is the status row, and the native bar is gone:\n{painted}"
    );
    assert!(
        !status_row(&painted).contains("test-model"),
        "no native section is left on the row:\n{painted}"
    );

    // Figures the bar does not show, and a session name longer than the bar's
    // 28-column display copy: each moves the payload, so the command runs again.
    // Usage is written on the registry entry, which is what every pane is
    // rebuilt from each frame — a write to the pane alone is undone at the next
    // draw.
    let session = "a-session-name-far-too-long-for-the-bar-to-show-whole";
    h.app.state_mut().name = session.to_string();
    h.app.registry.update(hrdr_agent::MAIN_KEY, |entry| {
        entry.usage.cost_usd = 0.42;
        entry.usage.cost_partial = true;
        entry.usage.cache_read_tokens = 800;
        entry.usage.cache_write_tokens = 120;
    });
    h.app
        .todos
        .lock()
        .expect("the todo list")
        .push(hrdr_agent::Todo {
            content: "count me".to_string(),
            id: 1,
            status: "pending".to_string(),
            evidence: None,
            waits_on: None,
            waits_on_todo: None,
        });
    h.render();
    h.wait_for("the second run", |msg| {
        matches!(msg, TurnMsg::StatusLine(_, Ok(_)))
    })
    .await;

    // The document: flat, one line, keyed by product, and carrying the absolute
    // working directory the command would resolve Git from.
    let payload =
        std::fs::read_to_string(&payload_path).expect("the command was handed the payload");
    assert!(!payload.contains('\n'), "one line of JSON: {payload}");
    let v: serde_json::Value = serde_json::from_str(&payload).expect("valid JSON");
    assert_eq!(v["product"], "hrdr");
    let cwd = h.app.dir_cwd.display().to_string();
    assert_eq!(v["dir"], cwd);
    assert!(
        std::path::Path::new(v["dir"].as_str().expect("a string")).is_absolute(),
        "dir is absolute, not the display form: {payload}"
    );
    // The width the command is asked to render for is the row's content width —
    // the terminal's 90 columns less the block's padding either side — because
    // that, not the terminal, is the room the line has.
    assert_eq!(
        v["terminal_width"].as_u64(),
        Some(crate::ui::inner_width(90) as u64),
        "the inner width, not the terminal's: {payload}"
    );
    assert_eq!(v["agent_state"], "idle");
    // The raw session name, not the bar's truncated display copy.
    assert_eq!(v["session"], session, "the raw session name: {payload}");
    // Usage the bar does not show, carried through from the pane's counters.
    assert_eq!(v["cost_usd"], 0.42);
    assert_eq!(v["cost_partial"], true);
    assert_eq!(v["cache_read_tokens"], 800);
    assert_eq!(v["cache_write_tokens"], 120);
    // No sub-agent exists in this harness; the counts are still present.
    assert_eq!(v["subagents_running"], 0);
    assert_eq!(v["subagents_total"], 0);
    assert_eq!(v["task_count"], 1, "the one pending todo");
    // The plain editor has no vim modes, so it claims none.
    assert!(v["vim_mode"].is_null(), "no vim mode: {payload}");
}

/// A command that never produced a line still reports its failure: the dim
/// reason takes the status row in place of the native bar, and the reader is told
/// once through the notice stack rather than being left with a bar that silently
/// does nothing.
#[cfg(unix)]
#[tokio::test]
async fn a_command_that_never_produced_a_line_shows_its_error() {
    let _data_home = isolated_data_home();
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = script(dir.path(), "#!/bin/sh\ncat >/dev/null\nexit 1\n");

    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        move |ui| {
            ui.statusline_command = Some(path.display().to_string());
            ui.statusline_interval_secs = 0;
        },
    )
    .await;

    let native = h.render();
    assert!(
        status_row(&native).contains("test-model"),
        "before the first run the native bar is up:\n{native}"
    );

    h.wait_for("the failed run", |msg| {
        matches!(msg, TurnMsg::StatusLine(_, Err(_)))
    })
    .await;

    let painted = h.render();
    assert!(
        painted.contains("status line failed"),
        "the failure is visible:\n{painted}"
    );
    assert!(
        painted.contains("exited with"),
        "and it says why:\n{painted}"
    );
    assert!(
        !status_row(&painted).contains("test-model"),
        "the error row takes the native bar's place:\n{painted}"
    );
    assert!(
        h.app
            .toasts
            .last_body()
            .is_some_and(|body| body.starts_with("status line command failed")),
        "the reader is told through a notice too: {:?}",
        h.app.toasts.last_body()
    );
}

/// A command that fails after a good run keeps the line it last printed, and the
/// failure is reported beside it — the row is never blanked, and the marker
/// survives even a line that fills the row.
#[cfg(unix)]
#[tokio::test]
async fn a_failing_command_keeps_the_previous_line_and_says_so() {
    let _data_home = isolated_data_home();
    let dir = tempfile::tempdir().expect("a temp dir");
    let marker = dir.path().join("ran");
    let payload_path = dir.path().join("payload.json");
    // First run prints a line wider than the row; every later run exits non-zero.
    let path = script(
        dir.path(),
        &format!(
            "#!/bin/sh\ncat > '{payload}'\n\
             if [ -f '{marker}' ]; then exit 3; fi\n\
             : > '{marker}'\n\
             printf 'stable line'\n\
             i=0\n\
             while [ $i -lt 200 ]; do printf x; i=$((i + 1)); done\n",
            payload = payload_path.display(),
            marker = marker.display()
        ),
    );

    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        move |ui| {
            ui.statusline_command = Some(path.display().to_string());
            ui.statusline_interval_secs = 0;
        },
    )
    .await;

    h.render();
    h.wait_for("the first line", |msg| {
        matches!(msg, TurnMsg::StatusLine(_, Ok(_)))
    })
    .await;
    assert!(h.render().contains("stable line"));

    // A task appearing changes the payload, so the line is stale and the command
    // runs again — this time it fails.
    h.app
        .todos
        .lock()
        .expect("the todo list")
        .push(hrdr_agent::Todo {
            content: "keep the bar alive".to_string(),
            id: 1,
            status: "pending".to_string(),
            evidence: None,
            waits_on: None,
            waits_on_todo: None,
        });
    h.render();
    h.wait_for("the failed run", |msg| {
        matches!(msg, TurnMsg::StatusLine(_, Err(_)))
    })
    .await;

    let painted = h.render();
    assert!(
        painted.contains("stable line"),
        "the last good line survives a failed run:\n{painted}"
    );
    assert!(
        painted.contains("status line failed"),
        "the failure is reported beside the line, not truncated away by it:\n{painted}"
    );
}

/// A hidden bar runs no command at all, and showing it again asks on the first
/// frame even with the document unmoved: hiding it invalidated the payload the
/// runner was holding, so a stale line is not what greets the row.
#[cfg(unix)]
#[tokio::test]
async fn a_hidden_bar_runs_no_command_and_re_showing_it_asks_again() {
    let _data_home = isolated_data_home();
    let dir = tempfile::tempdir().expect("a temp dir");
    // Every run appends a line: the count is the assertion, so nothing has to be
    // timed to know whether one happened.
    let log = dir.path().join("runs.log");
    let path = script(
        dir.path(),
        &format!(
            "#!/bin/sh\ncat >/dev/null\necho run >> '{}'\nprintf 'a custom line'\n",
            log.display()
        ),
    );
    let runs = || {
        std::fs::read_to_string(&log)
            .map(|log| log.lines().count())
            .unwrap_or(0)
    };
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        move |ui| {
            ui.statusline_command = Some(path.display().to_string());
            ui.statusline_interval_secs = 0;
        },
    )
    .await;

    // The visible bar asks once, and paints what comes back.
    h.render();
    h.wait_for("the first line", |msg| {
        matches!(msg, TurnMsg::StatusLine(..))
    })
    .await;
    assert_eq!(runs(), 1);
    assert!(h.render().contains("a custom line"));

    // Hidden: no row, so nowhere to paint and nothing to run.
    h.app.statusbar_mode = StatusBarMode::None;
    let painted = h.render();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(runs(), 1, "a hidden bar must not run the command");
    assert!(
        h.rx.try_recv().is_err(),
        "nor post a result for one it did not run"
    );
    assert!(
        !painted.contains("a custom line"),
        "nothing is painted while hidden:\n{painted}"
    );

    // Shown again with the document unmoved: the first visible frame asks again.
    h.app.statusbar_mode = StatusBarMode::Truncate;
    h.render();
    h.wait_for("the run after re-showing", |msg| {
        matches!(msg, TurnMsg::StatusLine(..))
    })
    .await;
    assert_eq!(runs(), 2, "re-showing the bar re-runs the command");
}

/// With no command configured the built-in bar is what draws, exactly as before
/// this feature existed: no payload is built, nothing is spawned, and the model
/// and session sections are where they always were.
#[tokio::test]
async fn the_native_bar_is_untouched_without_a_command() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.state_mut().name = "native".to_string();

    let painted = h.render();
    assert!(
        status_row(&painted).contains("test-model"),
        "the native bar shows the model:\n{painted}"
    );
    assert!(
        status_row(&painted).contains("native"),
        "and the session:\n{painted}"
    );
    assert!(h.app.status_line.line().is_none(), "no custom line exists");
    assert!(h.app.status_line.error().is_none(), "and nothing failed");
    // Nothing was spawned, so nothing arrives on the channel.
    assert!(h.rx.try_recv().is_err(), "no status-line run was started");
}
