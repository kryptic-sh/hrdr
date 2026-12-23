//! The background command panel: rows, status count, list and detail popups.

use super::*;

// ---------------------------------------------------------------------------
// Background command panel (slice 1)
// ---------------------------------------------------------------------------

/// A running command gets a panel row (label, marker, last log line) and the
/// status-bar count, both clickable. With nothing in the registry neither the
/// row nor the count renders — no dead click targets.
#[tokio::test]
async fn a_running_background_command_shows_a_panel_row_and_status_count() {
    let mut h = Harness::native().await;

    let empty = h.render();
    assert!(
        !empty.contains("#41"),
        "no command row with an empty registry: {empty}"
    );
    assert!(
        !empty.contains(" bg 1 "),
        "no running count with an empty registry: {empty}"
    );
    assert!(
        h.app.background_button.is_none(),
        "no status hit rect without a count"
    );
    assert!(
        !h.app
            .row_hits
            .iter()
            .any(|(_, hit)| matches!(hit, crate::ui::RowHit::Background(_, _))),
        "no background row hits with an empty registry"
    );

    push_background_command(
        &mut h,
        41,
        "shell: cargo test --workspace",
        "Compiling hrdr-tui\nstreaming line\n",
    );
    let screen = h.render_h(50);
    assert!(
        screen.contains("#41 shell: cargo test --workspace"),
        "the panel row shows the command: {screen}"
    );
    assert!(
        screen.contains("streaming line"),
        "the panel row shows the log's last line: {screen}"
    );
    assert!(
        screen.contains(" bg 1 "),
        "the status bar counts the running command: {screen}"
    );
    assert!(
        h.app.background_button.is_some(),
        "the count publishes a click rect"
    );
}

/// Clicking the panel row opens that command's detail popup with its log; the
/// status-bar count opens the snapshot list.
#[tokio::test]
async fn clicking_a_background_row_or_the_count_opens_its_snapshot() {
    let mut h = Harness::native().await;
    push_background_command(&mut h, 42, "watch: cargo watch -x test", "watching\n");
    h.app
        .background_tasks
        .lock()
        .unwrap()
        .iter_mut()
        .for_each(|task| task.log.push_str("tail of the log\n"));
    h.render_h(50);

    let (row, _) = h
        .app
        .row_hits
        .iter()
        .find(|(_, hit)| matches!(hit, crate::ui::RowHit::Background(42, None)))
        .cloned()
        .expect("the command's row is a click target");
    click_at(&mut h.app, row.x + 2, row.y);
    let popup = h.app.popup.as_ref().expect("the detail popup opened");
    assert!(
        popup.text.contains("tail of the log"),
        "the popup shows the command's log: {}",
        popup.text
    );
    assert!(
        popup.text.contains("#42 (normal)"),
        "the popup names the command: {}",
        popup.text
    );
    h.press(KeyCode::Esc);

    let count = h
        .app
        .background_button
        .expect("the running count is a click target");
    click_at(&mut h.app, count.x, count.y);
    let popup = h.app.popup.as_ref().expect("the list popup opened");
    assert!(
        popup
            .text
            .contains("#42 watch: cargo watch -x test — running"),
        "the list names every command: {}",
        popup.text
    );
}

/// `/background` is a frontend command, not a model turn: bare lists the
/// commands, an id opens one's detail, and an unknown id says so without a popup
/// or a request.
#[tokio::test]
async fn slash_background_lists_and_opens_a_command() {
    let mut h = Harness::new(vec![]).await;

    // Empty registry: an info line, not an empty popup.
    h.submit("/background").await;
    assert!(h.app.popup.is_none(), "nothing to list opens no popup");
    assert_eq!(
        h.app.toasts.last_body(),
        Some("no background commands"),
        "the empty list says so"
    );
    assert_eq!(
        h._mock.request_count(),
        0,
        "/background is not a model turn"
    );

    push_background_command(&mut h, 7, "shell: sleep 30", "started\n");
    h.submit("/background").await;
    let popup = h.app.popup.as_ref().expect("the list popup opened");
    assert!(
        popup.text.contains("#7 shell: sleep 30 — running"),
        "{}",
        popup.text
    );
    h.press(KeyCode::Esc);

    h.submit("/background #7").await;
    let popup = h.app.popup.as_ref().expect("the detail popup opened");
    assert!(popup.text.contains("started"), "{}", popup.text);
    h.press(KeyCode::Esc);

    h.submit("/background 999").await;
    assert!(
        h.app.popup.is_none(),
        "an unknown id is an info line, not a popup"
    );
    assert_eq!(
        h.app.toasts.last_body(),
        Some("no background command '999'"),
        "the unknown id says which one"
    );
    assert_eq!(h._mock.request_count(), 0);
}

/// A panel row can outlive its command: it finished, was delivered and was
/// pruned between the frame that drew the row and the click. The click says so
/// rather than opening a popup with nothing in it.
#[tokio::test]
async fn clicking_a_row_whose_command_vanished_says_so() {
    let mut h = Harness::new(vec![]).await;
    push_background_command(&mut h, 42, "shell: sleep 30", "");
    h.render_h(50);
    let (row, _) = h
        .app
        .row_hits
        .iter()
        .find(|(_, hit)| matches!(hit, crate::ui::RowHit::Background(42, None)))
        .cloned()
        .expect("the command's row is a click target");

    h.app.background_tasks.lock().unwrap().clear();
    click_at(&mut h.app, row.x + 2, row.y);
    assert!(h.app.popup.is_none(), "a vanished command opens no popup");
    assert_eq!(
        h.app.toasts.last_body(),
        Some("background command #42 is gone")
    );
}

/// The published count rect must name the cells the bar actually painted — an
/// off-by-one in `draw_statusbar` would keep the click working while aiming it
/// at the separator. On a bar too narrow for the section, truncation drops it
/// and no rect is published, so a click cannot open the panel.
#[tokio::test]
async fn the_status_count_rect_names_its_cells_and_drops_on_a_narrow_bar() {
    let mut h = Harness::native().await;
    push_background_command(&mut h, 41, "shell: sleep 30", "");

    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let rect = h.app.background_button.expect("the count publishes a rect");
    let buf = term.backend().buffer();
    let text: String = (rect.x..rect.x + rect.w)
        .filter_map(|x| {
            buf.cell(Position::new(x, rect.y))
                .map(|cell| cell.symbol().to_string())
        })
        .collect();
    assert_eq!(
        text, " bg 1 ",
        "the rect covers exactly the count's own cells"
    );

    // The command is still running, but this bar cannot show the section:
    // truncation drops it, so there is nothing to click.
    let mut narrow = Terminal::new(TestBackend::new(30, 30)).unwrap();
    narrow.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        h.app.background_button.is_none(),
        "a dropped count section publishes no rect"
    );
}

/// A section wider than the bar is re-wrapped inside the block, so the count
/// below it starts one row later than a one-row-per-section layout would place
/// it. The published rect must follow the rendered height: an under-sized
/// layout points it at the branch's overflow row instead of the count's cells.
#[tokio::test]
async fn a_wrapped_status_section_pushes_the_count_rect_to_its_real_row() {
    let mut h = Harness::native().await;
    push_background_command(&mut h, 41, "shell: sleep 30", "");
    h.app.statusbar_mode = StatusBarMode::Wrap;
    // Nerd mode gives the branch an icon and a trailing space: wider than the
    // bar's inner width, its whitespace breaks the first wrap row early, so the
    // section takes two rendered rows where a per-section count assumes one.
    h.app.icon_mode = hjkl_icons::IconMode::Nerd;
    h.app.branch = Some(format!("feature/{}", "x".repeat(48)));

    // 60 columns: the branch is wider than the bar's inner width and wraps.
    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let rect = h
        .app
        .background_button
        .expect("the count survives the wrapped branch");
    let buf = term.backend().buffer();
    let text: String = (rect.x..rect.x + rect.w)
        .filter_map(|x| {
            buf.cell(Position::new(x, rect.y))
                .map(|cell| cell.symbol().to_string())
        })
        .collect();
    assert_eq!(
        text, " bg 1 ",
        "the rect covers exactly the count's own cells"
    );

    // The branch paints across more than one row; the count cannot be on the
    // branch's first row, so the rect must sit below the row it starts on.
    let branch_row = (0..buf.area.height)
        .find(|&y| {
            (0..buf.area.width)
                .filter_map(|x| buf.cell(Position::new(x, y)))
                .map(|cell| cell.symbol())
                .collect::<String>()
                .contains("feature/")
        })
        .expect("the branch renders");
    assert!(
        rect.y > branch_row,
        "the count's rect row {} sits below the wrapped branch's first row {branch_row}",
        rect.y
    );
}

/// Past the cap the panel keeps a handful of rows and folds the rest into one
/// `… N more` row, which opens the full list — the panel never grows with the
/// registry.
#[tokio::test]
async fn the_panel_caps_its_rows_and_the_more_row_opens_the_list() {
    let mut h = Harness::new(vec![]).await;
    for id in 1..=7 {
        push_background_command(&mut h, id, &format!("shell: job {id}"), "");
    }
    let screen = h.render_h(50);
    for id in 1..=4 {
        assert!(
            screen.contains(&format!("#{id} shell: job {id}")),
            "row {id} is shown: {screen}"
        );
    }
    assert!(
        !screen.contains("#5 shell: job 5"),
        "the fifth command is folded into the more row: {screen}"
    );
    assert!(
        screen.contains("… 3 more"),
        "the folded tail is counted: {screen}"
    );

    let (row, _) = h
        .app
        .row_hits
        .iter()
        .find(|(_, hit)| matches!(hit, crate::ui::RowHit::BackgroundList))
        .cloned()
        .expect("the more row is a click target");
    click_at(&mut h.app, row.x + 2, row.y);
    let popup = h.app.popup.as_ref().expect("the full list opened");
    assert!(
        popup.text.contains("background commands (7)"),
        "the more row opens the whole list: {}",
        popup.text
    );
    assert!(
        popup.text.contains("#7 shell: job 7 — running"),
        "{}",
        popup.text
    );
}

/// Opening `/background <id>` for a running command refreshes live on every
/// render as new log lines arrive and when the command finishes with a result,
/// without reopening the popup or losing scroll state.
#[tokio::test]
async fn background_detail_popup_refreshes_live_as_output_arrives_and_command_finishes() {
    let mut h = Harness::native().await;
    push_background_command(&mut h, 51, "watch: cargo test", "line 1\n");
    h.submit("/background 51").await;

    let first = h.render_h(40);
    assert!(first.contains("line 1"), "initial log renders: {first}");
    assert!(
        !first.contains("result:"),
        "running command has no result section yet: {first}"
    );
    assert!(
        h.app.spinner_live(),
        "spinner stays live while background command runs"
    );

    // Append new output while the popup stays open — re-render refreshes live.
    {
        let mut tasks = h.app.background_tasks.lock().unwrap();
        let task = tasks.iter_mut().find(|t| t.id == 51).unwrap();
        task.log.push_str("line 2 streamed live\n");
    }
    let second = h.render_h(40);
    assert!(
        second.contains("line 2 streamed live"),
        "popup updates live with newly streamed log output: {second}"
    );

    // Mark the command finished with a result — re-render shows done + result.
    {
        let mut tasks = h.app.background_tasks.lock().unwrap();
        let task = tasks.iter_mut().find(|t| t.id == 51).unwrap();
        task.done = true;
        task.result = Some("exit status: 0 (all tests passed)".to_string());
    }
    let third = h.render_h(40);
    assert!(
        third.contains("— done"),
        "popup status updates live to done: {third}"
    );
    assert!(
        third.contains("result:") && third.contains("all tests passed"),
        "popup appends result live once finished: {third}"
    );
}

/// `F3` opens the interactive `/background` list, `Down`/`Up` (and `j`/`k`)
/// move selection, `Enter` opens the selected command's live detail popup,
/// `Esc` returns to the list, and `Esc` (or `F3`) dismisses the list.
#[tokio::test]
async fn f3_opens_background_list_with_keyboard_selection_and_enter_opens_detail() {
    let mut h = Harness::native().await;

    // Empty registry: F3 shows the empty-list toast rather than an empty popup.
    h.press(KeyCode::F(3));
    assert!(h.app.popup.is_none());
    assert_eq!(h.app.toasts.last_body(), Some("no background commands"));

    push_background_command(&mut h, 61, "shell: first job", "first-output\n");
    push_background_command(&mut h, 62, "watch: second job", "second-output\n");

    // F3 opens the selectable list.
    h.press(KeyCode::F(3));
    let screen = h.render_h(40);
    assert!(
        screen.contains("#61 shell: first job — running")
            && screen.contains("#62 watch: second job — running"),
        "F3 lists all commands: {screen}"
    );

    // Down selects the second command; Enter opens its live detail popup.
    h.press(KeyCode::Down);
    h.press(KeyCode::Enter);
    let detail = h.render_h(40);
    assert!(
        detail.contains("#62 (normal)")
            && detail.contains("watch: second job")
            && detail.contains("second-output"),
        "Enter opens the selected command's detail: {detail}"
    );
    assert!(
        h.app
            .popup
            .as_ref()
            .unwrap()
            .text
            .contains("#62 (normal) — running"),
        "detail popup text names the selected running command"
    );

    // Esc from a detail opened via the list returns to the list.
    h.press(KeyCode::Esc);
    assert!(
        matches!(
            h.app.popup.as_ref().map(|p| &p.kind),
            Some(crate::app::PopupKind::BackgroundList { .. })
        ),
        "Esc returns from list-opened detail to the list"
    );

    // F3 toggles the open list closed.
    h.press(KeyCode::F(3));
    assert!(h.app.popup.is_none(), "F3 closes the open background list");
}

/// Detached commands spawned by a delegated sub-agent appear session-wide:
/// counted in the status bar, keeping `spinner_live` armed, rendered in the
/// live panel with their sub-agent owner, listed by `/background` / `F3`, and
/// openable in the live detail popup.
#[tokio::test]
async fn subagent_background_commands_appear_session_wide_in_status_panel_list_and_detail() {
    let mut h = Harness::native().await;
    let sub_bg = std::sync::Arc::new(std::sync::Mutex::new(vec![hrdr_tools::BackgroundTask {
        id: 77,
        kind: hrdr_tools::BackgroundKind::Command,
        command_type: hrdr_tools::ShellCommandType::Verify,
        label: "verify: cargo test -p hrdr-app".to_string(),
        log: "running 12 tests\n".to_string(),
        ..Default::default()
    }]));
    let sub_key = h.app.registry.next_id();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: sub_key,
        bg_id: Some(3),
        tool_id: None,
        label: "reviewer".to_string(),
        model: "m".to_string(),
        provider: None,
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::Read,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: std::sync::Arc::clone(&sub_bg),
        usage: hrdr_agent::AgentUsage::default(),
        events: hrdr_agent::event_log(),
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: None,
        mailbox: hrdr_agent::Mailbox::new(),
        running: false,
        compacting: false,
        done: true,
        delivered: true,
        pinned: true,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
    });

    assert_eq!(
        h.app.running_background_commands(),
        1,
        "status-bar count includes sub-agent running commands"
    );
    assert!(
        h.app.spinner_live(),
        "spinner stays live for a running sub-agent command"
    );

    let screen = h.render_h(50);
    assert!(
        screen.contains(" bg 1 "),
        "status bar renders sub-agent running count: {screen}"
    );
    assert!(
        screen.contains("#77 [task#3 (reviewer)] verify: cargo test -p hrdr-app"),
        "live panel shows sub-agent command with owner: {screen}"
    );

    // F3 lists the sub-agent command and Enter opens its live detail popup.
    h.press(KeyCode::F(3));
    let list_screen = h.render_h(50);
    assert!(
        list_screen.contains("#77 [task#3 (reviewer)] verify: cargo test -p hrdr-app — running"),
        "background list shows sub-agent owner: {list_screen}"
    );
    h.press(KeyCode::Enter);
    let detail_screen = h.render_h(50);
    assert!(
        detail_screen.contains("#77 (verify) [task#3 (reviewer)] — running")
            && detail_screen.contains("running 12 tests"),
        "detail popup shows sub-agent owner and log: {detail_screen}"
    );

    // Live refresh works for sub-agent commands too.
    sub_bg.lock().unwrap()[0]
        .log
        .push_str("test result: ok. 12 passed\n");
    let refreshed = h.render_h(50);
    assert!(
        refreshed.contains("test result: ok. 12 passed"),
        "sub-agent command detail refreshes live: {refreshed}"
    );
}
