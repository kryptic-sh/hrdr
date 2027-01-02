//! The custom `statusline_command`: the document it receives on stdin and the
//! line it paints in place of the built-in bar.

use super::*;
#[cfg(unix)]
use crate::app::statusline::TEST_TIMEOUT;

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
    hrdr_test_support::write_script(&path, body);
    path
}

/// Wait for the next run of the status-line command, and return why it failed.
#[cfg(unix)]
async fn next_run(h: &mut Harness, what: &str) -> Result<(), String> {
    let wait = async {
        loop {
            let msg = h.rx.recv().await.expect("turn channel closed");
            let outcome = match &msg {
                TurnMsg::StatusLine(_, result) => {
                    Some(result.as_ref().map(drop).map_err(Clone::clone))
                }
                _ => None,
            };
            h.app.on_turn_msg(msg);
            if let Some(outcome) = outcome {
                return outcome;
            }
        }
    };
    // Longer than the command's own limit, so a slow one is reported as that.
    tokio::time::timeout(TEST_TIMEOUT * 2, wait)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

/// Wait for a run that has to print a line; a failed one panics with its reason.
#[cfg(unix)]
async fn wait_for_line(h: &mut Harness, what: &str) {
    if let Err(reason) = next_run(h, what).await {
        panic!("{what}: the status line command failed: {reason}");
    }
}

/// Wait for a run that has to exit with `code`, and not fail in another way.
#[cfg(unix)]
async fn wait_for_exit(h: &mut Harness, what: &str, code: i32) {
    assert_eq!(
        next_run(h, what).await,
        Err(format!("exited with {code}")),
        "{what}"
    );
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
    wait_for_line(&mut h, "the status line").await;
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
    wait_for_line(&mut h, "the status line").await;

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
        });
    h.render();
    wait_for_line(&mut h, "the second run").await;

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

/// A command that never produced a line still reports its failure: the muted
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

    wait_for_exit(&mut h, "the failed run", 1).await;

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
    wait_for_line(&mut h, "the first line").await;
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
        });
    h.render();
    wait_for_exit(&mut h, "the failed run", 3).await;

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
    wait_for_line(&mut h, "the first line").await;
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
    wait_for_line(&mut h, "the run after re-showing").await;
    assert_eq!(runs(), 2, "re-showing the bar re-runs the command");
}

/// A one-conversation harness for the two status-row geometry tests: the same
/// session drawn snug or padded, so the two frames differ only in the style.
///
/// Everything the frame names about the session is pinned, so neither the
/// header's `cwd` line nor the native bar's sections depend on the length of the
/// machine's temp dir: the display cwd is short and the session has a name of
/// its own. Toasts are dropped, because a machine whose temp dir is long enough
/// that the session cannot be saved raises a warning that is painted over the
/// status row — transient chrome this geometry is not about.
async fn geometry_harness(padded: bool) -> Harness {
    /// Short enough never to wrap the header at the harness's width.
    const DISPLAY_CWD: &str = "~/projects/hrdr";
    let mut h = Harness::build_with_ui(
        vec![MockReply::Text("hello world".to_string())],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| {
            ui.statusbar_renderer = Some("native".to_string());
            ui.statusline_padded = padded;
        },
    )
    .await;
    h.app.dir = DISPLAY_CWD.to_string();
    h.app.state_mut().name = "geometry".to_string();
    h.submit("ping one").await;
    h.app.toasts = hjkl_holler::HollerBus::new();
    h
}

/// The screen row the built-in bar paints its content on: the last row carrying
/// the model section.
fn status_row_index(rows: &[String]) -> usize {
    rows.iter()
        .rposition(|row| row.contains("test-model"))
        .expect("the native bar is drawn")
}

/// The screen row of the input box's own bottom row — the last row of its `┃`
/// chrome, below any transcript row wearing the same bar.
fn input_bottom_row(rows: &[String]) -> usize {
    rows.iter()
        .rposition(|row| row.starts_with(ui::BORDER_BAR))
        .expect("the input box is drawn")
}

/// The status row is snug by default: it paints on the screen's last row, with
/// no blank row below it and none between it and the input box, while keeping
/// the block's usual left/right padding. `statusline_padded = true` takes the
/// blank row above and below it back — two rows the transcript viewport gives
/// up, so the padded bar draws one row higher, the input box above it moves up
/// two rows, and the transcript's own lines stay on the rows they were on.
///
/// That last claim holds while the conversation fits the SMALLER — padded —
/// viewport: the transcript is bottom-anchored, so a conversation that overflows
/// it loses its oldest rows instead (see
/// `a_conversation_taller_than_the_padded_viewport_pins_its_newest_row`). The
/// screen is therefore rendered tall enough to leave room either way, because a
/// machine with a long temp dir wraps the header's `cwd` line and so makes the
/// header block a row taller.
#[tokio::test]
async fn the_status_row_is_flush_against_the_input_box_unless_padded() {
    let _data_home = isolated_data_home();
    /// Rows both frames are rendered at: enough that the conversation stays
    /// shorter than the padded viewport however the header wraps.
    const SCREEN_ROWS: u16 = 40;

    let mut snug = geometry_harness(false).await;
    let mut padded = geometry_harness(true).await;
    let snug_screen = snug.render_h(SCREEN_ROWS);
    let padded_screen = padded.render_h(SCREEN_ROWS);
    let rows_of = |screen: &str| -> Vec<String> { screen.lines().map(str::to_string).collect() };
    let snug_rows = rows_of(&snug_screen);
    let padded_rows = rows_of(&padded_screen);
    let height = snug_rows.len();
    assert_eq!(padded_rows.len(), height, "same terminal in both frames");

    let snug_row = status_row_index(&snug_rows);
    let padded_row = status_row_index(&padded_rows);
    assert_eq!(
        snug_row,
        height - 1,
        "snug: the status row is the screen's last row, with no gap below it:\n{snug_screen}"
    );
    assert_eq!(
        padded_row,
        height - 2,
        "padded: one row up, the block's blank padding row below it:\n{padded_screen}"
    );
    assert!(
        padded_rows[height - 1].trim().is_empty(),
        "the padded block's bottom padding row is blank: {:?}",
        padded_rows[height - 1]
    );
    assert!(
        padded_rows[height - 3].trim().is_empty(),
        "and so is its top padding row: {:?}",
        padded_rows[height - 3]
    );

    // Both styles lead with the block's usual left padding, and paint the same
    // content row.
    let pad = " ".repeat(ui::BLOCK_PAD_X);
    for (style, row) in [
        ("snug", &snug_rows[snug_row]),
        ("padded", &padded_rows[padded_row]),
    ] {
        assert!(
            row.starts_with(&pad),
            "{style}: the block's left padding: {row:?}"
        );
    }
    // The two frames carry the same session name, cwd, counts and model, so the
    // bar's own row is the same in both.
    assert_eq!(
        snug_rows[snug_row], padded_rows[padded_row],
        "the padded style adds blank rows, not padding of its own"
    );
    // The area the frame reserved matches what the style paints: the one row
    // snug, the content plus a blank row either side padded.
    assert_eq!(
        snug.app.status_rect.h, 1,
        "snug reserves the one row it paints"
    );
    assert_eq!(
        padded.app.status_rect.h, 3,
        "padded reserves its two blank rows too"
    );

    // The row directly above the snug bar is the input box's own bottom row —
    // it carries the prompt's left bar — so the bar sits flush against the box.
    assert!(
        snug_rows[snug_row - 1].starts_with(ui::BORDER_BAR),
        "snug: the input box's bottom row is immediately above the bar: {:?}",
        snug_rows[snug_row - 1]
    );

    // Blank rows directly above the status row: none snug (the input box's own
    // row is there), the status block's top padding row padded.
    let blanks_above = |rows: &[String], row: usize| -> usize {
        rows[..row]
            .iter()
            .rev()
            .take_while(|r| r.trim().is_empty())
            .count()
    };
    assert_eq!(
        blanks_above(&snug_rows, snug_row),
        0,
        "snug: no blank row between the input box and the bar:\n{snug_screen}"
    );
    assert_eq!(
        blanks_above(&padded_rows, padded_row),
        1,
        "padded: its top padding row between the input box and the bar:\n{padded_screen}"
    );

    // The premise the row comparison below rests on: the conversation fits the
    // smaller, padded viewport, so both frames draw it from their top. A wrapped
    // header — a long temp dir on the machine — is what would push it over.
    assert_eq!(
        (snug.app.max_scroll, padded.app.max_scroll),
        (0, 0),
        "the conversation fits both viewports, so neither scrolls it:\nsnug:\n{snug_screen}\npadded:\n{padded_screen}"
    );

    // The transcript's own rows are untouched — the same lines on the same rows
    // in both frames (a conversation shorter than the viewport draws from its
    // top) — while the input box and the bar below it move up by the two rows
    // the padded style reserves, which the transcript area takes.
    for needle in ["ping one", "hello world"] {
        let snug_line = line_index_of(&snug_screen, needle)
            .unwrap_or_else(|| panic!("{needle:?} is on screen snug:\n{snug_screen}"));
        let padded_line = line_index_of(&padded_screen, needle)
            .unwrap_or_else(|| panic!("{needle:?} is on screen padded:\n{padded_screen}"));
        assert_eq!(
            snug_line, padded_line,
            "{needle:?} sits on the same row in both styles\nsnug:\n{snug_screen}\npadded:\n{padded_screen}"
        );
    }
    assert_eq!(
        input_bottom_row(&padded_rows),
        input_bottom_row(&snug_rows) - 2,
        "padded: the input box above the taller status block moves up two rows"
    );
    assert_eq!(
        snug.app.transcript_height,
        padded.app.transcript_height + 2,
        "snug gives the transcript exactly the two rows the padded style takes"
    );
}

/// A conversation that overflows the padded viewport is pinned to its newest
/// row rather than its oldest: `scroll_offset == 0` follows the bottom, so the
/// two rows the padded style takes scroll the transcript's first two rows off
/// its top and the conversation's lines sit two rows higher than in the snug
/// frame, which still fits it exactly. Nothing about the chrome moves: the
/// status row stays flush snug and padded in the padded style.
///
/// The two overflowing rows come from text that wraps at the harness's width:
/// the welcome line naming `/login` and `/model`, and a `cwd` this test sets
/// itself — long enough to wrap — so the geometry does not depend on the ambient
/// temp dir being a long path, as it is on macOS and Windows CI.
#[tokio::test]
async fn a_conversation_taller_than_the_padded_viewport_pins_its_newest_row() {
    let _data_home = isolated_data_home();
    /// Long enough that the header's `cwd` line wraps, adding the row that —
    /// with the welcome text's own wrapped row — puts the conversation two rows
    /// over the padded viewport.
    const LONG_CWD: &str =
        "/home/runner/work/a-rather-long-checkout-name-like-the-ones-on-ci/worktree";

    let mut snug = geometry_harness(false).await;
    let mut padded = geometry_harness(true).await;
    for h in [&mut snug, &mut padded] {
        h.app.dir = LONG_CWD.to_string();
    }
    let snug_screen = snug.render();
    let padded_screen = padded.render();
    let rows_of = |screen: &str| -> Vec<String> { screen.lines().map(str::to_string).collect() };
    let snug_rows = rows_of(&snug_screen);
    let padded_rows = rows_of(&padded_screen);
    let height = snug_rows.len();
    assert_eq!(padded_rows.len(), height, "same terminal in both frames");

    assert_eq!(
        snug.app.max_scroll, 0,
        "the snug viewport still holds the conversation, so it draws from its top:\n{snug_screen}"
    );
    assert_eq!(
        padded.app.max_scroll, 2,
        "the padded viewport is two rows short of it, so it scrolls its top two rows off:\n{padded_screen}"
    );
    for needle in ["ping one", "hello world"] {
        let snug_line = line_index_of(&snug_screen, needle)
            .unwrap_or_else(|| panic!("{needle:?} is on screen snug:\n{snug_screen}"));
        let padded_line = line_index_of(&padded_screen, needle)
            .unwrap_or_else(|| panic!("{needle:?} is on screen padded:\n{padded_screen}"));
        assert_eq!(
            snug_line,
            padded_line + 2,
            "{needle:?} sits two rows higher in the padded frame, which pins its bottom\nsnug:\n{snug_screen}\npadded:\n{padded_screen}"
        );
    }

    // The chrome the padding decides does not move with the scroll: snug on the
    // screen's last row flush against the input box, padded one row up with its
    // two blank rows.
    assert_eq!(
        status_row_index(&snug_rows),
        height - 1,
        "snug: the status row is the screen's last row:\n{snug_screen}"
    );
    assert_eq!(
        input_bottom_row(&snug_rows),
        height - 2,
        "snug: the input box's bottom row is directly above the bar:\n{snug_screen}"
    );
    assert_eq!(
        status_row_index(&padded_rows),
        height - 2,
        "padded: one row up, its bottom padding row below it:\n{padded_screen}"
    );
    assert_eq!(
        input_bottom_row(&padded_rows),
        height - 4,
        "padded: the input box above the bar's top padding row:\n{padded_screen}"
    );
}

/// With no command configured and the native renderer selected, the built-in bar
/// is what draws, exactly as before hudr became the default: no payload is
/// built, nothing is spawned, and the model and session sections are where they
/// always were.
#[tokio::test]
async fn the_native_bar_is_untouched_without_a_command() {
    let _data_home = isolated_data_home();
    let mut h = Harness::native().await;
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

/// hudr's embedded bar is the default status row: it draws hudr's own segments,
/// and publishes none of the built-in bar's hit rects — a running command's
/// clickable ` bg N ` count included.
#[tokio::test]
async fn the_default_status_row_is_hudrs_bar_with_no_hit_rects() {
    let mut h = Harness::new(vec![]).await;
    // The native bar would draw a clickable count for this command.
    push_background_command(&mut h, 41, "shell: sleep 30", "");

    let painted = h.render();
    let row = status_row(&painted);
    // hudr's Nerd token icon: a segment the built-in bar never draws, so its
    // presence is what proves hudr's renderer owns the row.
    assert!(
        row.contains('\u{f062}'),
        "hudr's token segment is on the row: {row:?}\n{painted}"
    );
    // The command registered above is running, so hudr's background segment
    // draws its icon and count — the `running_background_commands → StatusInputs
    // → HudInput → segment` path, end to end.
    assert!(
        row.contains("\u{f085} 1"),
        "hudr's background segment draws its icon and count: {row:?}\n{painted}"
    );
    assert!(
        !row.contains(" bg 1 "),
        "the built-in count is not on hudr's row: {row:?}\n{painted}"
    );
    // The harness's pane runs unconfined (`SandboxMode::None`), and the mode
    // travels from the active pane's sandbox, through `Facts.sandbox` and into
    // hudr's own sandbox segment — the real draw path, not just a
    // `hudr_status` unit test. The nerd sandbox icon is hudr's, so the badge
    // cannot come from the built-in bar.
    assert!(
        row.contains("\u{f0483} Yolo"),
        "the unconfined session's badge is on hudr's row: {row:?}\n{painted}"
    );
    // hrdr's order for the right side: the input and output token counts,
    // then the sandbox badge — left of the quota bars and the context gauge,
    // which the row keeps rightmost so a badge whose label changes width
    // cannot shift the gauge.
    let tokens_in = row
        .find("\u{f062}")
        .unwrap_or_else(|| panic!("hudr's input token count is on the row: {row:?}"));
    let tokens_out = row
        .find("\u{f063}")
        .unwrap_or_else(|| panic!("hudr's output token count is on the row: {row:?}"));
    let badge = row
        .find("\u{f0483} Yolo")
        .unwrap_or_else(|| panic!("the badge is on the row: {row:?}"));
    assert!(
        tokens_in < tokens_out && tokens_out < badge,
        "the right side reads tokens in, tokens out, then the badge: {row:?}"
    );
    assert!(
        h.app.background_button.is_none(),
        "hudr's row publishes no hit rects"
    );
}

/// The sandbox mode travels from the active pane's confinement to the drawn
/// hudr row: the segment is fed by `active_pane_sandbox_mode()` through
/// `Facts.sandbox`, so a reader sees the mode where every other session fact
/// already is — and the default `write` mode draws no such segment.
#[tokio::test]
async fn the_jailed_sessions_hudr_bar_draws_the_mode() {
    let mut h = Harness::jailed(vec![]).await;
    assert!(
        h.app.active_pane_jailed(),
        "the harness opens the session jailed"
    );

    let painted = h.render();
    let row = status_row(&painted);
    assert!(
        row.contains("Jail"),
        "hudr's row carries the jail mode: {row:?}\n{painted}"
    );

    let mut write = Harness::build(vec![], 50, hrdr_tools::SandboxMode::Write, false).await;
    let painted = write.render();
    let row = status_row(&painted);
    assert!(
        !row.contains('\u{f0483}'),
        "a write session draws no sandbox segment: {row:?}\n{painted}"
    );
    assert!(
        !row.contains("Yolo") && !row.contains("Jail"),
        "and names no mode: {row:?}\n{painted}"
    );
}

/// `statusbar_renderer = "native"` is the opt-out: the built-in bar is back,
/// count rect and all, and none of hudr's segments are drawn.
#[tokio::test]
async fn the_native_renderer_draws_the_built_in_bar_and_its_count() {
    let mut h = Harness::native().await;
    h.app.state_mut().name = "native".to_string();
    push_background_command(&mut h, 41, "shell: sleep 30", "");

    let painted = h.render();
    let row = status_row(&painted);
    assert!(
        row.contains(" bg 1 "),
        "the built-in bar counts the running command: {row:?}\n{painted}"
    );
    assert!(
        row.contains("native"),
        "and right-aligns the session badge: {row:?}\n{painted}"
    );
    assert!(
        h.app.background_button.is_some(),
        "the count publishes its click rect"
    );
    assert!(
        !row.contains('\u{f062}'),
        "no hudr segment is drawn: {row:?}\n{painted}"
    );
}

/// hrdr's `[hudr]` table is layered over hudr's own config: the split
/// layout's `left` and `right` replace the segment lists, so the row is
/// hudr's render and not the built-in bar's.
#[tokio::test]
async fn a_hudr_override_table_changes_the_row() {
    let mut plain = Harness::new(vec![]).await;
    let plain_screen = plain.render();
    let plain_row = status_row(&plain_screen).trim().to_string();
    assert!(
        plain_row.contains('\u{f062}'),
        "the default hudr layout draws its token segment: {plain_row:?}"
    );

    let mut overridden = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| {
            ui.hudr = Some(
                toml::from_str("color = \"never\"\nlayout.left = [\"model\"]\nlayout.right = []")
                    .expect("a valid override table"),
            );
        },
    )
    .await;
    let screen = overridden.render();
    let row = status_row(&screen).trim().to_string();
    assert!(
        row.contains("test-model"),
        "the overridden layout still draws the model: {row:?}"
    );
    assert!(
        !row.contains('\u{f062}'),
        "the override replaced both sides of the split layout: {row:?}"
    );
    assert_ne!(row, plain_row, "the override changed the line hudr renders");
}

/// A config reload adopts the new `[hudr]` table: the row is redrawn from it,
/// not carried over from the config it replaced. (The reload also drops the
/// cached render outright, which the cache unit test pins.)
#[tokio::test]
async fn a_config_reload_applies_the_hudr_table() {
    let mut h = Harness::new(vec![]).await;
    let before = status_row(&h.render()).trim().to_string();
    assert!(
        before.contains('\u{f062}'),
        "the default layout draws its token segment: {before:?}"
    );

    let ui = hrdr_app::UiConfig {
        hudr: Some(
            toml::from_str("color = \"never\"\nlayout.left = [\"model\"]\nlayout.right = []")
                .expect("a valid override table"),
        ),
        ..Default::default()
    };
    let cfg = h.app.cfg.clone();
    h.app.apply_runtime_config(&cfg, &ui);

    let after = status_row(&h.render()).trim().to_string();
    assert!(
        after.contains("test-model"),
        "the reloaded layout draws the model: {after:?}"
    );
    assert!(
        !after.contains('\u{f062}'),
        "the reload replaced both sides of the split layout, cached render included: {after:?}"
    );
    assert_ne!(after, before);
}

/// A full `/reload` (`apply_config_reload`) reads `config.toml` from disk via
/// `UiConfig::load()` and re-applies CLI UI overrides on top: CLI flags keep
/// winning while non-overridden settings from the edited file still take
/// effect.
#[tokio::test]
async fn a_config_reload_from_disk_preserves_cli_ui_and_statusline_overrides() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let overrides = hrdr_app::UiLaunchOverrides {
        bell: Some(false),
        todo_ttl: Some(3),
        todo_panel_max_items: Some(2),
        statusbar_renderer: Some("native".to_string()),
        statusline_command: Some("cli-statusline".to_string()),
        statusline_interval_secs: Some(9),
        ..Default::default()
    };
    h.app.set_launch_overrides(hrdr_app::LaunchOverrides {
        ui: overrides,
        ..Default::default()
    });

    let cfg_path = hrdr_agent::config_file_path().expect("isolated config path");
    if let Some(parent) = cfg_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(
        &cfg_path,
        r#"
bell = true
thinking = true
todo_ttl = 42
todo_panel_max_items = 15
statusbar_renderer = "hudr"
statusline_command = "file-statusline"
statusline_interval_secs = 25
statusline_padded = true
"#,
    )
    .unwrap();

    h.app.apply_config_reload(true);

    assert!(!h.app.bell, "--no-bell outranks config.toml on reload");
    assert_eq!(
        h.app.todo_ttl, 3,
        "--todo-ttl outranks config.toml on reload"
    );
    assert_eq!(
        h.app.todo_panel_max_items, 2,
        "--todo-panel-max-items outranks config.toml on reload"
    );
    assert_eq!(
        h.app.statusbar_renderer,
        hrdr_app::StatusBarRenderer::Native,
        "--statusbar-renderer outranks config.toml on reload"
    );
    assert_eq!(
        h.app.status_line.command(),
        Some("cli-statusline"),
        "--statusline-command outranks config.toml on reload"
    );
    assert_eq!(
        h.app.status_line.interval(),
        std::time::Duration::from_secs(9),
        "--statusline-interval-secs outranks config.toml on reload"
    );
    assert!(
        h.app.statusline_padded,
        "a config.toml the launch flags do not contradict still lands on reload"
    );
    assert!(
        h.app.thinking,
        "non-overridden UI settings from config.toml still reload"
    );
}

/// The row is re-rendered when the payload or the width moves: a changed token
/// count reaches hudr's segments, and a narrower row truncates what it can show.
#[tokio::test]
async fn the_hudr_row_follows_the_payload_and_the_width() {
    let mut h = Harness::new(vec![]).await;
    let wide = h.render();

    // Usage lives on the registry entry: every pane is rebuilt from it each
    // frame, so a write to the pane alone is undone at the next draw.
    h.app.registry.update(hrdr_agent::MAIN_KEY, |entry| {
        entry.usage.tokens_in = 4_321;
    });
    let changed = h.render();
    assert_ne!(status_row(&changed).trim(), status_row(&wide).trim());
    assert!(
        status_row(&changed).contains("4.3k"),
        "the new count reaches hudr's token segment: {:?}",
        status_row(&changed)
    );

    let mut narrow = Terminal::new(TestBackend::new(30, 30)).unwrap();
    narrow.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let narrow = buffer_to_string(narrow.backend().buffer());
    assert!(
        status_row(&narrow).chars().count() < status_row(&changed).chars().count(),
        "a narrower row shows less: {:?}",
        status_row(&narrow)
    );
}

/// A `[hudr]` table hudr rejects is reported once as a notice, and the row is
/// still drawn from the config that loaded (here hudr's defaults).
#[tokio::test]
async fn a_rejected_hudr_override_is_noticed_once_and_still_paints() {
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| {
            // `theme` is a palette name in hudr's schema, not a table.
            ui.hudr =
                Some(toml::from_str("theme = { name = \"nord\" }").expect("a valid TOML table"));
        },
    )
    .await;

    let painted = h.render();
    assert!(
        status_row(&painted).contains("test-model"),
        "the loaded hudr config still paints the row:\n{painted}"
    );
    let notice = h
        .app
        .toasts
        .last_body()
        .expect("the rejected table is reported")
        .to_string();
    assert!(
        notice.starts_with("hudr status bar:") && notice.contains("theme"),
        "the notice names the rejected key: {notice}"
    );

    // A frame that changed nothing is not a second notice.
    h.render();
    let notices = h
        .app
        .toasts
        .history()
        .filter(|toast| toast.body.starts_with("hudr status bar:"))
        .count();
    assert_eq!(notices, 1, "reported once, not once per frame");
}

/// A configured `statusline_command` outranks the renderer: whichever of `hudr`
/// or `native` is selected, the command's line is what the row shows.
#[cfg(unix)]
#[tokio::test]
async fn a_status_line_command_outranks_both_renderers() {
    let _data_home = isolated_data_home();
    for renderer in ["hudr", "native"] {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = script(
            dir.path(),
            "#!/bin/sh\ncat >/dev/null\nprintf 'custom outranks both'\n",
        );
        let mut h = Harness::build_with_ui(
            vec![],
            50,
            hrdr_tools::SandboxMode::None,
            false,
            |_| {},
            move |ui| {
                ui.statusbar_renderer = Some(renderer.to_string());
                ui.statusline_command = Some(path.display().to_string());
                ui.statusline_interval_secs = 0;
            },
        )
        .await;

        h.render();
        wait_for_line(&mut h, "the status line").await;

        let painted = h.render();
        assert_eq!(
            status_row(&painted).trim(),
            "custom outranks both",
            "the command owns the row under the {renderer} renderer:\n{painted}"
        );
        assert!(
            !status_row(&painted).contains('\u{f062}'),
            "no hudr segment is left on the row:\n{painted}"
        );
    }
}

/// A chrome write (here the context window a probe answered) pushes the pane's
/// copy of the usage back onto the registry entry, and that copy can be a frame
/// behind the session spend `AgentRegistry::record` just folded in. The spend
/// on the entry is the agent's, so the write must leave it alone — or the
/// status line would drop a sub-agent's spend until the next `Usage` event.
#[tokio::test]
async fn a_chrome_update_keeps_the_session_spend_the_registry_folded_in() {
    let mut h = Harness::new(vec![]).await;
    h.render();
    h.app.agent.lock().await.set_session_cost(0.5);
    // A call with no cost of its own: the figure comes from the fold alone.
    h.app.registry.record(
        hrdr_agent::MAIN_KEY,
        &hrdr_agent::AgentEvent::Usage {
            prompt_tokens: 10,
            completion_tokens: 1,
            decode_ms: 0,
            cached_prompt_tokens: None,
            cache_creation_tokens: None,
            reasoning_tokens: None,
            cost_usd: None,
            session_cost_usd: None,
            cost_partial: false,
            rate_limits: None,
            quota: None,
        },
    );
    h.app
        .registry
        .update(hrdr_agent::MAIN_KEY, |e| e.usage.cost_partial = true);
    assert_eq!(
        h.app.state().usage.cost_usd,
        0.0,
        "the pane has not been synced since the fold"
    );

    h.app.set_active_context_window(Some(64_000));

    let usage = h.app.registry.usage(hrdr_agent::MAIN_KEY).expect("main");
    assert_eq!(
        usage.context_window,
        Some(64_000),
        "the chrome write landed"
    );
    assert_eq!(usage.cost_usd, 0.5, "the folded session total survives it");
    assert!(usage.cost_partial, "and so does its partial mark");
}

/// Register a finished sub-agent at a fresh key, with an agent behind it so a
/// command run in its pane has a conversation to read.
fn register_sub(h: &Harness, label: &str, provider: &str) -> u64 {
    let key = h.app.registry.next_id();
    let agent = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).expect("agent");
    h.app.registry.register(hrdr_agent::AgentEntry {
        key,
        bg_id: None,
        tool_id: None,
        label: label.to_string(),
        profile: None,
        model: "sub-model".to_string(),
        provider: Some(provider.to_string()),
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: hrdr_agent::AgentUsage::default(),
        events: hrdr_agent::event_log(),
        stamp: std::sync::Arc::new(hrdr_agent::StampSource::new()),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: hrdr_agent::AgentState::Loaded(hrdr_agent::AgentHandle::new(agent)),
        mailbox: hrdr_agent::Mailbox::new(),
        running: false,
        compacting: false,
        done: true,
        delivered: false,
        pinned: true,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
        residency: None,
    });
    key
}

/// One model call by the agent at `key`, accounted as `Agent::account_usage`
/// does: its price (if any) added to the session's shared counter, then
/// reported on the `Usage` event that agent emits.
async fn spend(h: &Harness, key: u64, cost_usd: Option<f64>) {
    let session = {
        let agent = h.app.agent.lock().await;
        let total = agent.session_cost() + cost_usd.unwrap_or(0.0);
        agent.set_session_cost(total);
        total
    };
    h.app.registry.record(
        key,
        &hrdr_agent::AgentEvent::Usage {
            prompt_tokens: 100,
            completion_tokens: 10,
            decode_ms: 0,
            cached_prompt_tokens: None,
            cache_creation_tokens: None,
            reasoning_tokens: None,
            cost_usd,
            session_cost_usd: (session > 0.0).then_some(session),
            cost_partial: false,
            rate_limits: None,
            quota: None,
        },
    );
}

/// The status line's `cost_usd` and `/status` report the session's spend
/// whichever pane is focused, not the focused sub-agent's copy of it — which
/// lags the moment any other agent makes a call.
#[tokio::test]
async fn a_focused_sub_agents_status_line_and_status_show_the_session_cost() {
    let mut h = Harness::new(vec![]).await;
    h.render();
    let sub = register_sub(&h, "researcher", "deepseek");
    spend(&h, hrdr_agent::MAIN_KEY, Some(0.25)).await;
    spend(&h, sub, Some(0.5)).await;
    // The main agent calls again after the sub-agent's last call.
    spend(&h, hrdr_agent::MAIN_KEY, Some(0.25)).await;
    h.app.sync_panes();
    h.app.panes.focus(hrdr_app::PaneId(sub));

    let payload = crate::app::statusline::payload_for(&h.app);
    let v: serde_json::Value = serde_json::from_str(&payload).expect("valid JSON");
    assert_eq!(v["provider"], "deepseek", "the sub-agent is focused");
    assert_eq!(v["cost_usd"], 1.0, "the session's spend: {payload}");

    h.type_str("/status");
    h.press(KeyCode::Enter);
    loop {
        let msg = h.rx.recv().await.expect("the status line arrives");
        h.app.on_turn_msg(msg);
        if h.app.popup.is_some() {
            break;
        }
    }
    let text = &h.app.popup.as_ref().expect("the status popup").text;
    assert!(text.contains("cost: $1.00"), "the session's spend:\n{text}");
}

/// Each agent's `/usage` row shows what that agent spent itself, beside one
/// session line with every agent's total; an ACP agent, which reports no cost,
/// shows its own as unknown rather than $0 or the session's figure.
#[tokio::test]
async fn each_agents_usage_row_shows_its_own_spend() {
    let mut h = Harness::new(vec![]).await;
    h.render();
    let priced = register_sub(&h, "researcher", "deepseek");
    let acp = register_sub(&h, "planner", "agy");
    spend(&h, hrdr_agent::MAIN_KEY, Some(0.25)).await;
    spend(&h, priced, Some(0.5)).await;
    spend(&h, acp, None).await;
    spend(&h, hrdr_agent::MAIN_KEY, Some(0.25)).await;
    h.app.sync_panes();

    let page = h.app.render_usage_page();
    let row = |label: &str| {
        page.lines()
            .find(|l| l.trim_start().starts_with(label))
            .unwrap_or_else(|| panic!("a row for {label}:\n{page}"))
            .to_string()
    };
    assert!(
        page.contains("cost (every agent): est. $1.00"),
        "the session's total:\n{page}"
    );
    assert!(
        row("researcher").ends_with("· est. $0.50"),
        "the sub-agent's own spend, not the session's:\n{page}"
    );
    assert!(
        row("planner").ends_with("· cost unknown"),
        "an ACP agent's own cost is unknown, not $0:\n{page}"
    );
    assert!(
        row("tokens:").ends_with("· est. $0.50"),
        "the main agent's own spend:\n{page}"
    );

    // Focusing a sub-agent changes nothing on the page: the main agent's own
    // spend stays at its head, and the sub-agent keeps its one row.
    h.app.panes.focus(hrdr_app::PaneId(priced));
    let focused = h.app.render_usage_page();
    assert_eq!(focused, page, "the page does not follow the focus");
    assert_eq!(
        focused.matches("researcher").count(),
        1,
        "the focused sub-agent appears once:\n{focused}"
    );
}

/// A ChatGPT/Codex pane's plan windows reach the status line's `quota` map
/// and the native bar's badge from the moment its response reports them,
/// without `/usage` having been opened — and a fresh report is not hidden behind
/// an older cached snapshot.
#[tokio::test]
async fn a_codex_quota_report_fills_the_status_line_quota_map_and_the_badge() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.update(hrdr_agent::MAIN_KEY, |entry| {
        entry.provider = Some("chatgpt".to_string());
        entry.model = "gpt-5.5".to_string();
    });
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let meter =
        |id: &str, label: &str, used_pct: f64, resets_at: Option<u64>| hrdr_app::QuotaMeter {
            id: id.to_string(),
            label: Some(label.to_string()),
            used_pct: Some(used_pct),
            resets_at,
            ..Default::default()
        };
    let pool = |meters: Vec<hrdr_app::QuotaMeter>| hrdr_app::QuotaPool {
        id: "codex".to_string(),
        label: None,
        description: None,
        url: None,
        state: Some(hrdr_app::QuotaPoolState::Available),
        meters,
    };
    // What the Codex parser makes of a `codex.rate_limits` event.
    let report = hrdr_app::QuotaReport {
        source: hrdr_app::UsageSource::StreamEvent,
        received_at: now,
        tier: Some("plus".to_string()),
        pools: vec![pool(vec![
            meter("primary", "5h", 30.0, Some(now + 3_600)),
            meter("secondary", "7d", 60.0, None),
        ])],
    };
    h.app.registry.record(
        hrdr_agent::MAIN_KEY,
        &hrdr_agent::AgentEvent::Usage {
            prompt_tokens: 10,
            completion_tokens: 1,
            decode_ms: 0,
            cached_prompt_tokens: None,
            cache_creation_tokens: None,
            reasoning_tokens: None,
            cost_usd: None,
            session_cost_usd: None,
            cost_partial: false,
            rate_limits: None,
            quota: Some(std::sync::Arc::new(report)),
        },
    );
    h.app.sync_panes();

    let payload: serde_json::Value =
        serde_json::from_str(&crate::app::statusline::payload_for(&h.app)).expect("JSON");
    let quota = &payload["quota"];
    let primary = quota["primary"]["remaining_fraction"]
        .as_f64()
        .expect("the 5-hour window is a bucket");
    assert!((primary - 0.7).abs() < 1e-9, "{payload}");
    let secondary = quota["secondary"]["remaining_fraction"]
        .as_f64()
        .expect("the weekly window is a bucket");
    assert!((secondary - 0.4).abs() < 1e-9, "{payload}");
    let reset = quota["primary"]["reset_in_seconds"]
        .as_u64()
        .expect("the reset time counts down");
    assert!(reset > 0 && reset <= 3_600, "{payload}");
    assert_eq!(
        h.app.focused_provider_usage_badge().as_deref(),
        Some("plus · 5h 30% 7d 60%"),
        "the native bar shows the live windows before /usage is opened"
    );

    // An older `/usage` snapshot does not win over the live report.
    h.app.on_turn_msg(TurnMsg::ProviderUsageRefreshed(vec![
        hrdr_app::ProviderUsageSnapshot {
            provider: "openai".to_string(),
            auth_kind: hrdr_app::ProviderAuthKind::OAuth,
            billing: hrdr_app::ProviderBilling::Subscription {
                tier: Some("plus".to_string()),
                pools: vec![pool(vec![meter("primary", "5h", 5.0, None)])],
            },
            weekly: hrdr_app::PeriodTotals::default(),
            monthly: hrdr_app::PeriodTotals::default(),
            source: hrdr_app::UsageSource::ResponseHeaders,
            fetched_at: Some(now - 600),
            error: None,
            today_cost_usd: None,
            console_url: None,
            usage_route: None,
        },
    ]));
    h.app.sync_panes();
    assert_eq!(
        h.app.focused_provider_usage_badge().as_deref(),
        Some("plus · 5h 30% 7d 60%"),
        "the live reading, not the cached 5%"
    );
}

/// A fake ACP agent that advertises `quota` (payloads from the ACP Quotas and
/// Limits RFD's example): its pools and meters reach the status bar from the
/// live connection as soon as the turn ends, and its `/usage` card after a
/// refresh, which asks the agent again.
#[tokio::test]
async fn a_fake_acp_agents_quota_reaches_its_usage_card_and_the_status_bar() {
    use tokio::io::{
        AsyncBufReadExt,
        AsyncWriteExt,
    };

    let mut h = Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, |cfg| {
        cfg.model = "claude-acp://opus".parse().expect("a model ref")
    })
    .await;
    let (c2s_client, c2s_server) = tokio::io::duplex(64 * 1024);
    let (s2c_server, s2c_client) = tokio::io::duplex(64 * 1024);
    let client = Arc::new(hrdr_agent::acp::AcpClient::from_io(
        tokio::io::BufReader::new(s2c_client),
        c2s_client,
    ));
    h.app.agent.try_lock().expect("idle").set_acp_client(client);

    // The RFD's example, its reset times moved into the future: an exhausted
    // pool whose every window has reset is no longer shown (`QuotaPool::lapsed`).
    let snapshot = serde_json::json!({
        "pools": [
            {
                "poolId": "plan",
                "label": "Plan usage",
                "state": "exhausted",
                "meters": [
                    { "meterId": "five_hour", "label": "5-hour limit", "usedPercent": 100,
                      "window": "PT5H", "resetsAt": "2099-10-06T18:00:00Z", "status": "exceeded" },
                    { "meterId": "seven_day", "label": "Weekly limit", "usedPercent": 64,
                      "window": "P7D", "resetsAt": "2099-10-09T09:00:00Z", "status": "ok" }
                ]
            },
            {
                "poolId": "extra_usage",
                "label": "Extra usage",
                "state": "available",
                "meters": [
                    { "meterId": "monthly_cap", "label": "Monthly spend limit", "used": 12.4,
                      "limit": 50, "unit": "USD", "usedPercent": 24.8,
                      "resetsAt": "2099-11-01T00:00:00Z", "status": "ok" }
                ]
            }
        ]
    });
    let server = tokio::spawn(async move {
        let mut server_in = tokio::io::BufReader::new(c2s_server);
        let mut server_out = s2c_server;
        let mut methods = Vec::new();
        let mut line = String::new();
        loop {
            line.clear();
            if server_in.read_line(&mut line).await.expect("read") == 0 {
                break;
            }
            let req: serde_json::Value = serde_json::from_str(line.trim()).expect("json");
            let Some(method) = req["method"].as_str().map(str::to_string) else {
                continue;
            };
            let result = match method.as_str() {
                "initialize" => serde_json::json!({
                    "protocolVersion": 1,
                    "agentCapabilities": { "quota": {} }
                }),
                "quota/status" => snapshot.clone(),
                "session/new" => serde_json::json!({
                    "sessionId": "sess-usage",
                    "models": {
                        "currentModelId": "opus",
                        "availableModels": [{ "modelId": "opus", "name": "Opus" }]
                    }
                }),
                "session/prompt" => serde_json::json!({ "stopReason": "end_turn" }),
                _ => continue,
            };
            methods.push(method);
            let reply = serde_json::json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
            let mut bytes = serde_json::to_vec(&reply).expect("serialize");
            bytes.push(b'\n');
            server_out.write_all(&bytes).await.expect("write");
            server_out.flush().await.expect("flush");
            if methods.iter().filter(|m| *m == "quota/status").count() == 2 {
                break;
            }
        }
        methods
    });

    h.submit("how much is left?").await;

    // The bar reads the idle agent's live connection: no `/usage` yet.
    assert!(h.app.provider_usage.is_empty(), "nothing cached yet");
    assert_eq!(
        h.app.focused_provider_usage_badge().as_deref(),
        Some("5-hour limit 100% Weekly limit 64% · exhausted")
    );
    let payload: serde_json::Value =
        serde_json::from_str(&crate::app::statusline::payload_for(&h.app)).expect("valid JSON");
    let quota = payload["quota"].as_object().expect("a quota map");
    let keys: Vec<&str> = quota.keys().map(String::as_str).collect();
    assert_eq!(keys, ["five_hour", "monthly_cap", "seven_day"], "{payload}");

    h.type_str("/usage");
    h.press(KeyCode::Enter);
    while h.app.provider_usage_loading {
        let msg = h.rx.recv().await.expect("the refresh arrives");
        h.app.on_turn_msg(msg);
    }
    let methods = server.await.expect("server task");
    assert_eq!(
        methods,
        [
            "initialize",
            "quota/status",
            "session/new",
            "session/prompt",
            "quota/status"
        ],
        "asked after initialize and again on the /usage refresh"
    );

    let card = h
        .app
        .provider_usage_for("claude-acp")
        .expect("a claude-acp card");
    assert_eq!(card.source, hrdr_app::UsageSource::Acp);
    let page = h.app.popup.as_ref().expect("usage popup").text.clone();
    assert!(page.contains("claude-acp (acp)"), "{page}");
    for row in [
        "Plan usage",
        "5-hour limit",
        "Weekly limit",
        "Extra usage",
        "Monthly spend limit",
    ] {
        assert!(page.contains(row), "{row} is listed:\n{page}");
    }
}

/// A `quota/status_update` pushed while a turn holds the agent's lock still
/// reaches the status bar and a `/usage` collection immediately: the live
/// quota handle is read without the agent's lock.
#[tokio::test]
async fn a_mid_turn_quota_push_reaches_the_status_bar_and_usage_collection() {
    use tokio::io::{
        AsyncBufRead,
        AsyncBufReadExt,
        AsyncWrite,
        AsyncWriteExt,
    };

    async fn read_request<R: AsyncBufRead + Unpin>(reader: &mut R) -> serde_json::Value {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).await.expect("read") > 0);
        serde_json::from_str(line.trim()).expect("JSON-RPC request")
    }

    async fn send_json<W: AsyncWrite + Unpin>(writer: &mut W, value: &serde_json::Value) {
        let mut bytes = serde_json::to_vec(value).expect("serialize");
        bytes.push(b'\n');
        writer.write_all(&bytes).await.expect("write");
        writer.flush().await.expect("flush");
    }

    fn snapshot(used_percent: u64) -> serde_json::Value {
        serde_json::json!({
            "pools": [{
                "poolId": "plan",
                "label": "Plan usage",
                "state": "available",
                "meters": [{
                    "meterId": "five_hour",
                    "label": "5-hour limit",
                    "usedPercent": used_percent,
                    "window": "PT5H",
                    "resetsAt": "2099-10-06T18:00:00Z",
                    "status": "ok"
                }]
            }]
        })
    }

    let mut h = Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, |cfg| {
        cfg.model = "claude-acp://opus".parse().expect("a model ref")
    })
    .await;
    let (c2s_client, c2s_server) = tokio::io::duplex(64 * 1024);
    let (s2c_server, s2c_client) = tokio::io::duplex(64 * 1024);
    let client = Arc::new(hrdr_agent::acp::AcpClient::from_io(
        tokio::io::BufReader::new(s2c_client),
        c2s_client,
    ));
    h.app.agent.try_lock().expect("idle").set_acp_client(client);

    let (push_tx, push_rx) = tokio::sync::oneshot::channel::<()>();
    let (pushed_tx, pushed_rx) = tokio::sync::oneshot::channel::<()>();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let mut server_in = tokio::io::BufReader::new(c2s_server);
        let mut server_out = s2c_server;

        let init = read_request(&mut server_in).await;
        assert_eq!(init["method"], "initialize");
        send_json(
            &mut server_out,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": init["id"],
                "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": { "quota": {} }
                }
            }),
        )
        .await;

        let quota = read_request(&mut server_in).await;
        assert_eq!(quota["method"], "quota/status");
        send_json(
            &mut server_out,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": quota["id"],
                "result": snapshot(10)
            }),
        )
        .await;

        let new = read_request(&mut server_in).await;
        assert_eq!(new["method"], "session/new");
        send_json(
            &mut server_out,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": new["id"],
                "result": {
                    "sessionId": "sess-midturn",
                    "models": {
                        "currentModelId": "opus",
                        "availableModels": [{ "modelId": "opus", "name": "Opus" }]
                    }
                }
            }),
        )
        .await;

        let prompt = read_request(&mut server_in).await;
        assert_eq!(prompt["method"], "session/prompt");
        send_json(
            &mut server_out,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": { "stopReason": "end_turn" }
            }),
        )
        .await;

        push_rx.await.expect("the test asks for the mid-turn push");
        send_json(
            &mut server_out,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "method": "quota/status_update",
                "params": snapshot(42)
            }),
        )
        .await;
        pushed_tx.send(()).expect("the push was written");
        stop_rx.await.expect("the test ends");
    });

    h.submit("how much is left?").await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while h.app.focused_provider_usage_badge().as_deref() != Some("5-hour limit 10%") {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the first snapshot reaches the bar");

    let guard = h.app.agent.try_lock().expect("the agent is idle");
    push_tx.send(()).expect("trigger the push");
    pushed_rx.await.expect("the update was written");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while h.app.focused_provider_usage_badge().as_deref() != Some("5-hour limit 42%") {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a mid-turn push reaches the status bar while the agent lock is held");

    let sources = h.app.collect_live_acp_quota();
    let source = sources
        .get("claude-acp")
        .expect("the busy pane still contributes its live ACP connection");
    let pools = source.cached().pools.expect("the pushed snapshot");
    assert_eq!(pools[0].meters[0].used_pct, Some(42.0));

    drop(guard);
    stop_tx.send(()).expect("stop the server");
    server.await.expect("server task clean");
}

/// An OpenCode Go pane refused for a spent limit shows it in the status line's
/// `quota` map, on the native bar's badge and on the `go` card of an open
/// `/usage` page as the refusal arrives — not on Zen's card, which shares Go's
/// credential. (Its leaving once the reset passes is
/// `an_exhausted_pool_leaves_the_bar_and_the_page_once_it_resets`.)
#[tokio::test]
async fn a_go_usage_limit_shows_on_the_bar_and_the_open_go_card() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.update(hrdr_agent::MAIN_KEY, |entry| {
        entry.provider = Some("go".to_string());
        entry.model = "glm-5".to_string();
    });
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    // What the Go client makes of a 429 `GoUsageLimitError` naming `5 hour`.
    let refusal = hrdr_app::QuotaReport {
        source: hrdr_app::UsageSource::TooManyRequests,
        received_at: now,
        tier: None,
        pools: vec![hrdr_app::QuotaPool {
            id: "5_hour".to_string(),
            label: Some("5 hour".to_string()),
            description: None,
            url: None,
            state: Some(hrdr_app::QuotaPoolState::Exhausted),
            meters: vec![hrdr_app::QuotaMeter {
                id: "5_hour".to_string(),
                label: Some("5 hour".to_string()),
                used_pct: Some(100.0),
                resets_at: Some(now + 3_600),
                status: Some(hrdr_app::QuotaMeterStatus::Exceeded),
                ..Default::default()
            }],
        }],
    };
    let metered = |provider: &str| hrdr_app::ProviderUsageSnapshot {
        provider: provider.to_string(),
        auth_kind: hrdr_app::ProviderAuthKind::ApiKey,
        billing: hrdr_app::ProviderBilling::Metered,
        weekly: hrdr_app::PeriodTotals::default(),
        monthly: hrdr_app::PeriodTotals::default(),
        source: hrdr_app::UsageSource::None,
        fetched_at: None,
        error: None,
        today_cost_usd: None,
        console_url: None,
        usage_route: None,
    };

    h.type_str("/usage");
    h.press(KeyCode::Enter);
    h.app.on_turn_msg(TurnMsg::ProviderUsageRefreshed(vec![
        metered("go"),
        metered("zen"),
    ]));
    let page = h.app.popup.as_ref().expect("usage popup").text.clone();
    assert!(!page.contains("5 hour"), "nothing refused yet:\n{page}");

    // The refused call's own event (no `Usage` follows a refusal), recorded on
    // the agent's entry by its turn and then delivered to the frontend.
    let ev = hrdr_agent::AgentEvent::Quota(Some(std::sync::Arc::new(refusal)));
    h.app.registry.record(hrdr_agent::MAIN_KEY, &ev);
    h.app.apply_event(ev);

    let payload: serde_json::Value =
        serde_json::from_str(&crate::app::statusline::payload_for(&h.app)).expect("JSON");
    let bucket = &payload["quota"]["5_hour"];
    assert_eq!(
        bucket["remaining_fraction"].as_f64(),
        Some(0.0),
        "{payload}"
    );
    let reset = bucket["reset_in_seconds"]
        .as_u64()
        .expect("a reset countdown");
    assert!(reset > 3_500 && reset <= 3_600, "{payload}");
    assert_eq!(
        h.app.focused_provider_usage_badge().as_deref(),
        Some("5 hour 100% · exhausted")
    );

    let page = h.app.popup.as_ref().expect("usage popup").text.clone();
    // A card is its heading and the deeper-indented rows under it.
    let card = |provider: &str| {
        let heading = format!("  {provider} (api-key)");
        let mut lines = page.lines().skip_while(|l| *l != heading);
        let first = lines
            .next()
            .unwrap_or_else(|| panic!("a {provider} card:\n{page}"));
        std::iter::once(first)
            .chain(lines.take_while(|l| l.starts_with("    ")))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let go = card("go");
    assert!(go.contains("    5 hour · exhausted"), "{go}");
    assert!(
        go.contains("100%") && go.contains("exceeded") && go.contains("(resets in"),
        "{go}"
    );
    assert!(!card("zen").contains("5 hour"), "{page}");
}

/// The status-line command starts in the user's home directory in jail, and
/// outside jail inherits the test process's working directory (the session's
/// open folder is only the process cwd at launch). The payload's `dir` still
/// carries the real session cwd in both modes.
#[cfg(unix)]
#[tokio::test]
async fn the_status_line_command_starts_in_home_in_jail_and_inherits_the_process_cwd_outside() {
    let _data_home = isolated_data_home();
    let home = hrdr_tools::program_start_dir().expect("the test sandbox sets a home");
    for (sandbox, read_only, expected) in [
        (
            hrdr_tools::SandboxMode::None,
            false,
            std::env::current_dir().expect("test cwd"),
        ),
        (hrdr_tools::SandboxMode::Jail, true, home.clone()),
    ] {
        let dir = tempfile::tempdir().expect("a temp dir");
        let pwd_file = dir.path().join("pwd.txt");
        let payload_file = dir.path().join("payload.json");
        let path = script(
            dir.path(),
            &format!(
                "#!/bin/sh\npwd -P > '{}'\ncat > '{}'\nprintf 'dir ok'\n",
                pwd_file.display(),
                payload_file.display()
            ),
        );
        let mut h = Harness::build_with_ui(
            vec![],
            50,
            sandbox,
            read_only,
            |_| {},
            move |ui| {
                ui.statusline_command = Some(path.display().to_string());
                ui.statusline_interval_secs = 0;
            },
        )
        .await;
        h.render();
        wait_for_line(&mut h, "the status line").await;
        let actual = std::fs::canonicalize(
            std::fs::read_to_string(&pwd_file)
                .expect("the command recorded its cwd")
                .trim(),
        )
        .expect("the recorded cwd exists");
        let expected = std::fs::canonicalize(&expected).expect("the expected cwd exists");
        assert_eq!(
            actual, expected,
            "{sandbox:?}: the command starts in the process cwd outside jail and in home inside it"
        );
        let payload: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&payload_file).expect("the command read the payload"),
        )
        .expect("valid JSON");
        assert_eq!(
            payload["dir"],
            h.app.dir_cwd.display().to_string(),
            "{sandbox:?}: the payload still carries the real session cwd"
        );
    }
}
