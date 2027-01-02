//! The frame around the transcript: status bar, loader, scroll buttons and
//! input box.

use super::*;

/// A pending message renders as a tinted block, with a blank row between its
/// text and the `Queued` badge that closes it.
#[tokio::test]
async fn the_queued_badge_sits_below_a_blank_row() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("hold this thought");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.pending().len(), 1, "the message is pending");

    let mut term = Terminal::new(TestBackend::new(50, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);
    // Columns 0..49: the last one is the transcript's scrollbar, not content.
    let row = |y: u16| -> String {
        (0..49)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };

    let text_y = (0..24)
        .find(|&y| row(y).contains("hold this thought"))
        .expect("the pending message renders");
    let badge_y = (0..24)
        .find(|&y| row(y).contains("Queued"))
        .expect("the badge renders");

    assert_eq!(
        badge_y,
        text_y + 2,
        "one row between the text and the badge"
    );
    let gap = row(text_y + 1);
    assert_eq!(without_bar(&gap), "", "and it is blank:\n{screen}");
    // Inside the block, so it carries the block's own background.
    assert_eq!(
        buf.cell(Position::new(2, text_y + 1)).unwrap().bg,
        h.app.theme.user_bg,
        "the blank row is inside the block:\n{screen}"
    );
}

/// Exactly one untinted row separates the scrollback from the input pane, even
/// when a tinted block (a user prompt) runs right up to the bottom of it.
///
/// The blank belongs to the layout, not to the block: `flush` no longer trails a
/// separator after the last block, so two tinted surfaces can't merge into one
/// slab and an untinted one can't leave a two-row hole.
#[tokio::test]
async fn one_blank_row_separates_the_scrollback_from_the_input() {
    for last_is_tinted in [true, false] {
        let mut h = Harness::new(vec![]).await;
        // Overflow the transcript so its final block reaches the input pane.
        for i in 0..40 {
            h.app.push_entry(Entry::system(format!("filler {i}")));
        }
        if last_is_tinted {
            h.app.push_entry(Entry::user("prompt"));
        } else {
            h.app.push_entry(Entry::assistant("output"));
        }
        h.type_str("draft");

        let mut term = Terminal::new(TestBackend::new(50, 20)).unwrap();
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        let buf = term.backend().buffer();
        let screen = buffer_to_string(buf);
        let row = |y: u16| -> String {
            (0..50)
                .filter_map(|x| {
                    buf.cell(Position::new(x, y))
                        .map(|c| c.symbol().to_string())
                })
                .collect()
        };
        // Column 2 is inside every block's padding, past the `┃` bar at column 0.
        let bg_at = |y: u16| buf.cell(Position::new(2, y)).unwrap().bg;

        let draft_y = (0..20)
            .find(|&y| row(y).contains("draft"))
            .expect("the draft renders");
        // The pane's own top pad is tinted; above it must sit exactly one blank,
        // untinted row, and above that the transcript's last row.
        let gap_y = draft_y - 2;
        assert_eq!(
            bg_at(draft_y - 1),
            h.app.theme.user_bg,
            "the input's top pad ({last_is_tinted}):\n{screen}"
        );
        assert_eq!(
            row(gap_y).trim(),
            "",
            "the gap row is blank ({last_is_tinted}):\n{screen}"
        );
        assert_eq!(
            bg_at(gap_y),
            Color::Reset,
            "the gap row is untinted ({last_is_tinted}):\n{screen}"
        );
        // And it is the *only* one: the transcript's last row is the block's own
        // bottom pad, tinted when the block is.
        let want = if last_is_tinted {
            h.app.theme.user_bg
        } else {
            Color::Reset
        };
        assert_eq!(
            bg_at(gap_y - 1),
            want,
            "the transcript's last row is the block's bottom pad ({last_is_tinted}):\n{screen}"
        );
    }
}

/// Two scroll buttons — "↓ Press END ↓" and "↑ Press HOME ↑" — float side by
/// side two rows above the input pane when scrolled up, and click to the newest
/// output / the top of the session respectively.
#[tokio::test]
async fn the_scroll_buttons_float_above_the_input_and_are_clickable() {
    use crossterm::event::{
        MouseButton,
        MouseEvent,
        MouseEventKind,
    };

    let mut h = Harness::new(vec![]).await;
    for i in 0..30 {
        h.app.push_entry(Entry::system(format!("filler {i}")));
    }
    h.type_str("draft");

    let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        h.app.end_button.is_none() && h.app.home_button.is_none(),
        "no buttons while following"
    );

    // Scroll up: both buttons appear.
    h.app.scroll_offset = 5;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let end = h.app.end_button.expect("the END button is drawn");
    let home = h.app.home_button.expect("the HOME button is drawn");
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);

    // Read only a button's own columns — the rest of the row is transcript.
    let label = |rect: crate::app::HitRect| -> String {
        (rect.x..rect.x + rect.w)
            .filter_map(|x| {
                buf.cell(Position::new(x, rect.y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let end_label = label(end);
    let end_trimmed = end_label.trim();
    assert!(
        end_trimmed.starts_with('↓') && end_trimmed.ends_with('↓'),
        "END arrows: {end_label:?}\n{screen}"
    );
    assert!(end_trimmed.contains("Press END"), "{screen}");
    let home_label = label(home);
    let home_trimmed = home_label.trim();
    assert!(
        home_trimmed.starts_with('↑') && home_trimmed.ends_with('↑'),
        "HOME arrows: {home_label:?}\n{screen}"
    );
    assert!(home_trimmed.contains("Press HOME"), "{screen}");
    // Side by side: HOME sits to the right of END, on the same row.
    assert_eq!(end.y, home.y, "same row:\n{screen}");
    assert!(home.x >= end.x + end.w, "HOME right of END:\n{screen}");

    // Directly above the input pane, on the layout's spacer row — close enough
    // to read as part of the input, without covering the pane itself.
    let pane_top = (0..20)
        .find(|&y| buf.cell(Position::new(2, y)).unwrap().bg == h.app.theme.user_bg)
        .expect("the input pane renders");
    assert_eq!(end.y + 1, pane_top, "one row above the pane:\n{screen}");

    // Clicking HOME jumps to the top of the session.
    h.app.on_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: home.x + 1,
        row: home.y,
        modifiers: crossterm::event::KeyModifiers::empty(),
    });
    assert_eq!(
        h.app.scroll_offset, h.app.max_scroll,
        "the HOME click jumped to the top"
    );

    // Clicking END resumes following the newest output.
    h.app.on_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: end.x + 1,
        row: end.y,
        modifiers: crossterm::event::KeyModifiers::empty(),
    });
    assert_eq!(h.app.scroll_offset, 0, "the END click resumed following");
}

/// Compaction is the one loader that shows in normal mode: nothing else on
/// screen says the conversation is being summarized, so its indicator is not
/// gated behind `/verbose` the way the inference loader is.
#[tokio::test]
async fn the_compacting_indicator_shows_even_in_normal_mode() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .registry
        .update(hrdr_agent::MAIN_KEY, |e| e.compacting = true);

    let mut term = Terminal::new(TestBackend::new(60, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("compacting context — summarizing the conversation"),
        "the compacting indicator shows without /verbose:\n{screen}"
    );

    // With compaction over and no turn in flight, there is no working row of
    // any kind: the row belongs to a running turn, and the stats rows to
    // `/verbose`.
    h.app
        .registry
        .update(hrdr_agent::MAIN_KEY, |e| e.compacting = false);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        !screen.contains("inferring")
            && !screen.contains("generating")
            && !screen.contains("waiting for")
            && !screen.contains("running tools")
            && !screen.contains("writing…"),
        "no loader without a turn:\n{screen}"
    );
}

/// The loader sits exactly one blank row off the surface above it, whether
/// that surface is tinted (a user prompt) or untinted (an assistant reply).
/// Its separator is conditional on the block above — an untinted block's own
/// bottom pad already is the blank row, so the loader never stacks a second
/// one under it.
#[tokio::test]
async fn the_loader_is_one_blank_row_off_the_block_above() {
    // Draw and count the blank rows between the last transcript block's content
    // and the loader's first non-empty line (columns skip the scrollbar).
    let blanks_above = |h: &mut Harness| -> (u16, u16) {
        let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        let buf = term.backend().buffer();
        let row_at = |y: u16| -> String {
            (0..59)
                .filter_map(|x| {
                    buf.cell(Position::new(x, y))
                        .map(|c| c.symbol().to_string())
                })
                .collect()
        };
        let y = (0..30u16)
            .find(|&y| row_at(y).contains("inferring"))
            .expect("the loader renders");
        let blanks = (0..y)
            .rev()
            .take_while(|&by| row_at(by).trim().is_empty())
            .count() as u16;
        (y, blanks)
    };

    // Tinted above: the user prompt's solid pad, then the loader's separator.
    let mut h = Harness::new(vec![]).await;
    h.app.push_entry(Entry::user("the prompt"));
    h.app.verbose = true;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    let (y_tinted, blanks_tinted) = blanks_above(&mut h);

    // Untinted above: the assistant reply's own blank bottom pad.
    let mut h = Harness::new(vec![]).await;
    h.app.push_entry(Entry::assistant("the reply"));
    h.app.verbose = true;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    let (y_untinted, blanks_untinted) = blanks_above(&mut h);

    assert_eq!(
        blanks_tinted, 1,
        "one blank under a tinted block (loader at row {y_tinted})"
    );
    assert_eq!(
        blanks_untinted, 1,
        "one blank under an untinted block (loader at row {y_untinted})"
    );
}

/// The loader tracks the *model*, not the turn: it hides while the model's tool
/// calls run, because the model is idle then — and its clock stops with it, so a
/// slow tool doesn't inflate the turn's reported inference time.
#[tokio::test]
async fn the_loader_stops_while_the_models_tools_run() {
    use hrdr_agent::AgentEvent;

    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.app.resume_inference_for_test();
    // The clock is the *agent's*, kept on its registry entry — the main agent's is
    // read exactly the way a sub-agent's is.
    let turn = |h: &Harness| {
        h.app
            .registry
            .turn(hrdr_agent::MAIN_KEY)
            .expect("the session's agent is in the registry")
    };
    assert!(turn(&h).inferring(), "the model works as the turn opens");

    // A tool round opens: the model handed off and is now idle.
    h.inject(AgentEvent::ToolStart {
        id: "a".into(),
        name: "shell".into(),
        args: "{}".into(),
    });
    h.inject(AgentEvent::ToolStart {
        id: "b".into(),
        name: "shell".into(),
        args: "{}".into(),
    });
    assert!(!turn(&h).inferring(), "idle while its tools run");
    let frozen = turn(&h).infer_elapsed();

    let mut term = Terminal::new(TestBackend::new(60, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        !screen.contains("inferring") && !screen.contains("generating"),
        "no stats row while tools run:\n{screen}"
    );
    // The turn is still going, and the short row says so — one row, the model
    // idle behind it, naming the tool when the calls have no description.
    assert!(
        screen.contains("running 2 tools: shell"),
        "the working line names the tool phase:\n{screen}"
    );
    // The clock is frozen: the banked time doesn't advance across a pause.
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert_eq!(turn(&h).infer_elapsed(), frozen, "the clock stopped");

    // One of two tools returning is not enough — the model is still waiting.
    let end = |id: &str| AgentEvent::ToolEnd {
        id: id.into(),
        name: "shell".into(),
        result: "ok".into(),
        ok: true,
    };
    h.inject(end("a"));
    assert!(
        !turn(&h).inferring(),
        "one tool of two is still outstanding"
    );

    // The last one hands control back: the model works again, and the clock runs.
    h.inject(end("b"));
    assert!(turn(&h).inferring(), "the model resumed");
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert!(turn(&h).infer_elapsed() > frozen, "the clock restarted");

    // The turn ends: the model stops, whatever was in flight.
    h.finish_turn();
    assert!(!turn(&h).inferring(), "the turn is over");
}

/// The loader belongs to **the agent on screen**. A turn is per agent, so its
/// clock is per agent: a sub-agent working shows *its* loader, and the main agent
/// working while you read a sub-agent shows none.
///
/// Regression: the loader was driven by the main agent's clock whichever agent was
/// being viewed — so a sub-agent's pane claimed to be "generating" the main agent's
/// tokens, and a sub-agent grinding away under an idle main agent showed nothing.
#[tokio::test]
async fn the_loader_belongs_to_the_agent_on_screen() {
    let mut h = Harness::new(vec![]).await;
    h.app.verbose = true; // the loader is verbose-only chrome; this test is about it
    let sub = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: 1,
        bg_id: None,
        tool_id: Some("call-1".to_string()),
        label: "explorer".to_string(),
        profile: None,
        model: "haiku".to_string(),
        provider: None,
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
        agent: hrdr_agent::AgentState::Loaded(hrdr_agent::AgentHandle::new(sub)),
        mailbox: hrdr_agent::Mailbox::new(),
        running: true,
        compacting: false,
        done: false,
        delivered: false,
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
        residency: None,
    });

    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();

    // The sub-agent is working; the main agent is idle. On main: no loader — it is
    // not the main agent that is busy.
    h.app.registry.begin_turn(1);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        !screen.contains("inferring") && !screen.contains("generating"),
        "the main agent is idle, so its view shows no loader:\n{screen}"
    );

    // Switch to the sub-agent: the loader is there, running *its* clock.
    h.app.focus_pane(hrdr_app::PaneId(1));
    h.app
        .registry
        .record(1, hrdr_agent::AgentEvent::Text("looking".into()));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("generating"),
        "the agent on screen is working, so its loader shows:\n{screen}"
    );

    // Its tool runs: the model is idle, so the stats rows hide — its own pane,
    // its own clock — and the short row takes over.
    h.app.registry.record(
        1,
        &hrdr_agent::AgentEvent::ToolStart {
            id: "t1".into(),
            name: "grep".into(),
            args: "{}".into(),
        },
    );
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        !screen.contains("inferring") && !screen.contains("generating"),
        "no stats row while the agent's own tool runs:\n{screen}"
    );
    assert!(
        screen.contains("searching for a pattern"),
        "the working line follows the pane on screen:\n{screen}"
    );
}

/// The loader closes the transcript while a turn runs: it is the last thing in
/// the scrollback — below the todo panel, above the input — with a blank row
/// above it, and it scrolls with everything else instead of holding a row of
/// every frame for itself.
#[tokio::test]
async fn the_generating_line_closes_the_transcript() {
    let mut h = Harness::new(vec![]).await;
    h.app.verbose = true; // the loader is verbose-only chrome; this test is about it
    h.type_str("draft");
    // A panel between the loader and the input, so "top-most" is a real claim.
    *h.app.todos.lock().unwrap() = vec![hrdr_agent::Todo {
        content: "ship it".to_string(),
        id: 0,
        status: "in_progress".to_string(),
        evidence: None,
        waits_on: None,
    }];
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    // The loader tracks the *model* working, not merely a turn being in flight.
    h.app.resume_inference_for_test();

    let mut term = Terminal::new(TestBackend::new(56, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);
    let row = |y: u16| -> String {
        (0..56)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let cell = |y: u16| buf.cell(Position::new(2, y)).unwrap().clone();
    let find = |needle: &str| {
        (0..24)
            .find(|&y| row(y).contains(needle))
            .unwrap_or_else(|| panic!("no {needle} row:\n{screen}"))
    };

    let loader_y = find("inferring");
    // It heads the panels: above the todo list, and above the input pane.
    assert!(loader_y < find("ship it"), "above the todos:\n{screen}");
    assert!(loader_y < find("draft"), "above the input:\n{screen}");

    // A blank, untinted row above it (the panel before it ends with its own
    // tinted pad, so this one is the spacer), and the loader row itself is
    // untinted — it is a status line, not a block.
    assert_eq!(
        without_bar(&row(loader_y - 1).chars().take(55).collect::<String>()),
        "",
        "blank row above the loader:\n{screen}"
    );
    assert_eq!(
        cell(loader_y - 1).bg,
        Color::Reset,
        "untinted spacer:\n{screen}"
    );
    assert_eq!(
        cell(loader_y).bg,
        Color::Reset,
        "untinted loader:\n{screen}"
    );

    // Scrolling up takes it away with the rest of the scrollback — that is the
    // point of moving it in: nothing outside the transcript owns a row.
    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let scrolled = buffer_to_string(term.backend().buffer());
    assert!(
        !scrolled.contains("inferring"),
        "the loader scrolls with the transcript:\n{scrolled}"
    );
}

/// The one-row working line shows on every turn in normal mode; the statistics
/// rows (`inferring`/`generating` with ctx, tok/s, ttft) are still
/// `/verbose`-only chrome.
#[tokio::test]
async fn the_stats_rows_are_still_verbose_only() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.app.resume_inference_for_test();
    assert!(!h.app.verbose, "normal mode is the default");
    let screen = h.render();
    assert!(
        screen.contains("waiting for test-model"),
        "the working line shows in normal mode:\n{screen}"
    );
    assert!(
        !screen.contains("inferring") && !screen.contains("generating"),
        "the stats rows do not:\n{screen}"
    );

    h.app.verbose = true;
    assert!(
        h.render().contains("inferring"),
        "/verbose on brings the stats rows back"
    );
}

/// The working line names every phase of a turn without `/verbose` — waiting
/// for the model, writing, the running tool's own description, then the second
/// round's own wait and its writing after the tools return — as one row at
/// every width: the Esc hint drops first, then the description shortens to the
/// kind of work, and the row never wraps, so the layout does not move when a
/// turn changes phase.
#[tokio::test]
async fn the_working_line_names_every_phase_without_verbose() {
    use hrdr_agent::AgentEvent;

    // Pin the turn clock so the wall time in the row is deterministic
    // (`human_duration` rounds up to whole seconds; 5.5s reads as `6s` for
    // half a second, 33.5s as `34s`).
    let pin = |h: &mut Harness, ago_ms: u64| {
        h.app.registry.update(hrdr_agent::MAIN_KEY, |e| {
            e.turn.started =
                Some(std::time::Instant::now() - std::time::Duration::from_millis(ago_ms));
        });
    };
    // The working rows: the loader is the one row drawn at the left edge (one
    // leading space, no block pad) that leads with a spinner frame — an
    // activity summary running mid-turn wears its block's two-column pad and
    // the spinner past it.
    let working_rows = |screen: &str| -> Vec<String> {
        screen
            .lines()
            .filter(|l| {
                let mut chars = l.chars();
                chars.next() == Some(' ')
                    && chars
                        .next()
                        .is_some_and(|c| ('\u{2800}'..='\u{28FF}').contains(&c))
            })
            .map(str::to_string)
            .collect()
    };
    // Exactly one working row on screen, leading with a spinner frame, whose
    // text after that frame is `tail`. Returns the frame, so a caller can pin
    // that the spinner moves.
    let expect_row = |h: &mut Harness, width: u16, tail: &str| -> char {
        let screen = h.render_w(width);
        let rows = working_rows(&screen);
        assert_eq!(
            rows.len(),
            1,
            "exactly one working row at {width} columns:\n{screen}"
        );
        // The transcript's rightmost column is the scrollbar's strip; the row's
        // content stops before it.
        let content: String = rows[0].chars().take(usize::from(width - 1)).collect();
        let row = without_bar(&content);
        let mut chars = row.chars();
        let frame = chars.next().expect("the spinner leads the row");
        assert!(
            ('\u{2800}'..='\u{28FF}').contains(&frame),
            "a braille spinner frame, got {frame:?}:\n{screen}"
        );
        assert_eq!(
            chars.as_str(),
            tail,
            "the row at {width} columns:\n{screen}"
        );
        frame
    };

    let mut h = Harness::new(vec![]).await;
    assert!(!h.app.verbose, "normal mode is the default");

    // No turn, no row.
    let idle = h.render();
    assert!(
        working_rows(&idle).is_empty(),
        "no working row without a turn:\n{idle}"
    );

    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);

    // Waiting for the first token: the model is named, and the hint is what
    // gives first when the width runs out — then the model's name.
    pin(&mut h, 5_500);
    expect_row(
        &mut h,
        120,
        " waiting for test-model… · 6s · Esc Esc to stop",
    );
    pin(&mut h, 5_500);
    expect_row(
        &mut h,
        60,
        " waiting for test-model… · 6s · Esc Esc to stop",
    );
    pin(&mut h, 5_500);
    expect_row(&mut h, 40, " waiting for test-model… · 6s");
    pin(&mut h, 5_500);
    expect_row(&mut h, 24, " waiting… · 6s");
    // Exactly the width of the full row: the row gives way to the named one
    // instead of losing its last cell to the scrollbar's strip, and one column
    // more shows it whole.
    pin(&mut h, 5_500);
    expect_row(&mut h, 49, " waiting for test-model… · 6s");
    pin(&mut h, 5_500);
    expect_row(
        &mut h,
        50,
        " waiting for test-model… · 6s · Esc Esc to stop",
    );

    // The first token arrived: writing.
    h.inject(AgentEvent::Text("ok".into()));
    for width in [120, 60, 40] {
        pin(&mut h, 5_500);
        expect_row(&mut h, width, " writing… · 6s · Esc Esc to stop");
    }

    // The round reports before its tools run, as a real round does — the
    // report is what closes the round in the clock.
    h.inject(AgentEvent::Usage {
        prompt_tokens: 1_000,
        completion_tokens: 42,
        decode_ms: 120,
        cached_prompt_tokens: None,
        cache_creation_tokens: None,
        reasoning_tokens: None,
        cost_usd: None,
        session_cost_usd: None,
        cost_partial: false,
        rate_limits: None,
        quota: None,
    });

    // A tool round opens: running the call's own description, still one row.
    // The transcript reserves its rightmost column for the scrollbar, so at 40
    // columns the loader has 39 and the description gives way to the kind of
    // work there.
    h.inject(AgentEvent::ToolStart {
        id: "t1".into(),
        name: "shell".into(),
        args: serde_json::json!({
            "command": "cargo test -p hrdr-tui",
            "description": "run the session tests",
        })
        .to_string(),
    });
    for (width, tail) in [
        (
            120,
            " running \"run the session tests\" · 34s · Esc Esc to stop",
        ),
        (
            60,
            " running \"run the session tests\" · 34s · Esc Esc to stop",
        ),
        (40, " running a command · 34s"),
    ] {
        pin(&mut h, 33_500);
        expect_row(&mut h, width, tail);
    }
    // The spinner rides the wall clock, so it keeps turning while the model's
    // own working clock is frozen on a tool call: the same row pinned two
    // frames apart must lead with two different frames.
    pin(&mut h, 5_280);
    let first_frame = expect_row(&mut h, 40, " running \"run the session tests\" · 6s");
    pin(&mut h, 5_520);
    let second_frame = expect_row(&mut h, 40, " running \"run the session tests\" · 6s");
    assert_ne!(
        second_frame, first_frame,
        "the spinner advances while tools run"
    );

    // The tools return and the model is asked again: the second round's own
    // wait is a wait. The turn's first token is behind us, but this round has
    // streamed nothing yet, so the row names the model it waits on once more.
    h.inject(AgentEvent::ToolEnd {
        id: "t1".into(),
        name: "shell".into(),
        result: String::new(),
        ok: true,
    });
    pin(&mut h, 5_500);
    expect_row(
        &mut h,
        120,
        " waiting for test-model… · 6s · Esc Esc to stop",
    );
    pin(&mut h, 5_500);
    expect_row(
        &mut h,
        60,
        " waiting for test-model… · 6s · Esc Esc to stop",
    );
    pin(&mut h, 5_500);
    expect_row(&mut h, 40, " waiting for test-model… · 6s");
    pin(&mut h, 5_500);
    expect_row(&mut h, 24, " waiting… · 6s");

    // A long model name must not swap places with the hint: when neither the
    // named row nor the hint fits, the row drops to the bare phase — never the
    // hint without the name.
    h.app.registry.update(hrdr_agent::MAIN_KEY, |e| {
        e.model = "a-very-long-model-name!".to_string();
    });
    pin(&mut h, 5_500);
    expect_row(&mut h, 40, " waiting… · 6s");

    // The second round streams: writing again.
    h.inject(AgentEvent::Text("more".into()));
    for width in [120, 60, 40] {
        pin(&mut h, 5_500);
        expect_row(&mut h, width, " writing… · 6s · Esc Esc to stop");
    }

    // The turn ends: the row goes with it.
    h.app.registry.end_turn(hrdr_agent::MAIN_KEY);
    let done = h.render();
    assert!(
        working_rows(&done).is_empty(),
        "no working row after the turn:\n{done}"
    );
}

/// `Esc Esc` cancels the main agent's turn — so the hint is offered on the
/// main pane and withheld on a sub-agent's, where the chord would cancel a
/// different turn than the one the row describes.
#[tokio::test]
async fn the_esc_hint_appears_only_where_esc_stops_that_turn() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .registry
        .register(subagent_entry(7, "call-7".into(), false));
    h.app.registry.begin_turn(7);
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    // Fold the registered agent into the pane list, or focusing it is a no-op.
    h.app.sync_panes();

    // Reading the sub-agent's pane: its turn is on screen, but Esc would stop
    // the main agent's — so the row promises nothing.
    h.app.focus_pane(hrdr_app::PaneId(7));
    let screen = h.render();
    assert!(
        screen.contains("waiting for"),
        "the sub-agent's working row shows:\n{screen}"
    );
    assert!(
        !screen.contains("Esc Esc to stop"),
        "no Esc hint over a turn Esc cannot stop:\n{screen}"
    );

    // On the main pane the chord really does stop the turn in flight.
    h.app.focus_pane(hrdr_app::PaneId::MAIN);
    let screen = h.render();
    assert!(
        screen.contains("Esc Esc to stop"),
        "the hint where Esc stops this turn:\n{screen}"
    );
}

/// The user's own surfaces — the prompt block and the input pane — wear a bar
/// down their left edge, running their whole height. A tool call shares the
/// prompt's background but not its bar; it isn't the user speaking.
#[tokio::test]
async fn the_prompt_and_input_wear_a_left_bar() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("prompt here"));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"echo hi"}"#.into(),
        result: "hi".into(),
        ok: true,
        done: true,
    }));
    // The lone tool call collapses behind its summary; fan it out so its box —
    // the surface the bar assertions check — renders.
    h.app.verbose = true;
    h.type_str("typing");

    let mut term = Terminal::new(TestBackend::new(54, 26)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);
    let cell = |y: u16| buf.cell(Position::new(0, y)).unwrap();
    let row = |y: u16| -> String {
        (0..54)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let row_of = |needle: &str| (0..26).find(|&y| row(y).contains(needle)).unwrap();

    // The prompt block: the bar spans its padding rows too.
    let prompt_y = row_of("prompt here");
    for y in prompt_y - 1..=prompt_y + 1 {
        assert_eq!(cell(y).symbol(), "┃", "bar on row {y}:\n{screen}");
        assert_eq!(cell(y).fg, h.app.theme.prompt_border);
        assert_eq!(cell(y).bg, h.app.theme.user_bg);
    }

    // The tool block shares the background but wears no bar.
    let tool_y = row_of("✓ shell");
    assert_eq!(
        cell(tool_y).symbol(),
        " ",
        "no bar on a tool block:\n{screen}"
    );
    assert_eq!(
        buf.cell(Position::new(2, tool_y)).unwrap().bg,
        h.app.theme.user_bg
    );

    // The input pane: bar down its whole height, padding rows included.
    let input_y = row_of("typing");
    for y in input_y - 1..=input_y + 1 {
        assert_eq!(cell(y).symbol(), "┃", "bar on input row {y}:\n{screen}");
        assert_eq!(cell(y).fg, h.app.theme.prompt_border);
    }
}

/// The status bar renders through the block renderer: two columns of padding
/// either side in both styles, and the blank row above and below its content
/// only in the padded style — the snug default sits on the screen's last row,
/// flush against the input box.
#[tokio::test]
async fn the_status_bar_is_a_padded_block_only_when_asked() {
    let mut h = Harness::native().await;
    // One row, so the gauge label this test keys off can't be split across a
    // wrap. Where the bar wraps depends on the section widths, which vary with
    // the platform's temp paths — the padding under test does not.
    h.app.statusbar_mode = hrdr_app::StatusBarMode::Truncate;
    let mut term = Terminal::new(TestBackend::new(54, 26)).unwrap();
    let row = |buf: &Buffer, y: u16| -> String {
        (0..54)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };

    // Snug, the default: the content is the screen's last row, so nothing sits
    // below it, and the row above it is the input box's own bottom row.
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer().clone();
    let screen = buffer_to_string(&buf);
    let status_y = (0..26)
        .find(|&y| row(&buf, y).contains("of 1.0k"))
        .expect("the status bar renders");
    assert_eq!(status_y, 25, "the snug bar is the last row:\n{screen}");
    assert!(
        row(&buf, status_y - 1).starts_with(crate::ui::BORDER_BAR),
        "the input box sits directly above it:\n{screen}"
    );
    assert!(
        row(&buf, status_y).starts_with("  "),
        "two columns of padding:\n{screen}"
    );
    // The content is laid out at the inner width, so the last two columns are
    // always padding.
    for x in [52u16, 53] {
        assert_eq!(
            buf.cell(Position::new(x, status_y)).unwrap().symbol(),
            " ",
            "column {x} is padding:\n{screen}"
        );
    }

    // Padded: a blank row above and below the content row, the content one row
    // up from the screen's bottom.
    h.app.statusline_padded = true;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer().clone();
    let screen = buffer_to_string(&buf);
    let status_y = (0..26)
        .find(|&y| row(&buf, y).contains("of 1.0k"))
        .expect("the status bar renders");
    assert_eq!(status_y, 24, "the padded bar sits one row up:\n{screen}");
    assert_eq!(
        row(&buf, status_y - 1).trim(),
        "",
        "blank row above:\n{screen}"
    );
    // Its own trailing pad row is the last row on the screen — the status bar is
    // the bottom-most chrome now that the footer is gone.
    assert_eq!(
        row(&buf, status_y + 1).trim(),
        "",
        "blank row below:\n{screen}"
    );
    assert_eq!(
        status_y + 1,
        25,
        "the padded bar sits at the bottom:\n{screen}"
    );
    for x in [52u16, 53] {
        assert_eq!(
            buf.cell(Position::new(x, status_y)).unwrap().symbol(),
            " ",
            "column {x} is padding in the padded style too:\n{screen}"
        );
    }
}

/// There is no footer: the row that used to carry the editor's mode, the draft
/// size and the keybindings is gone entirely. The keys live in `/help`, and the
/// mode is signalled by the cursor's shape (see `tui::sync_cursor`).
#[tokio::test]
async fn the_footer_is_gone_and_the_keys_live_in_help() {
    let mut h = Harness::new(vec![]).await;
    h.type_str("draft");

    let mut term = Terminal::new(TestBackend::new(70, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        !screen.contains("[TEXT]"),
        "the mode left the screen:\n{screen}"
    );
    assert!(
        !screen.contains("~2 tok · 5 ch"),
        "the draft size left the screen:\n{screen}"
    );
    assert!(
        !screen.contains("Enter=send"),
        "the keybindings left the screen:\n{screen}"
    );

    // `/help` lists them, including the plain engine's own hint. (A fresh
    // harness: the draft above would otherwise prefix the command.)
    let mut h = Harness::new(vec![]).await;
    h.type_str("/help");
    h.press(KeyCode::Enter);
    // `/help` is a data command: its output lives in the Esc-dismissible popup.
    let help = h
        .app
        .popup
        .as_ref()
        .map(|p| p.text.clone())
        .expect("/help popup");
    assert!(help.contains("Keys:"), "the engine's keys:\n{help}");
    assert!(help.contains("Enter=send"), "the engine's keys:\n{help}");
    assert!(help.contains("Ctrl+G=$EDITOR"), "{help}");
    assert!(help.contains("@path attaches a file"), "{help}");
    assert!(help.contains("click a tool block"), "{help}");
    // The keys lead the page, in a fixed order — the engine's own hint, then
    // composing, the drafts and clipboard, stopping, the background list and
    // the shell escape, the transcript, and the mouse — with the command list
    // last. Nothing may stand ahead of `Keys:`.
    assert!(help.starts_with("Keys:"), "the keys open the page:\n{help}");
    let ordered = [
        "Keys:",
        "Enter=send",
        "Ctrl+G=$EDITOR",
        "Ctrl+C×2=quit",
        "@path attaches a file",
        "Up/Down recalls history",
        "Ctrl+S stashes the draft",
        "Ctrl+C stashes it too",
        "Ctrl+] pastes the clipboard",
        "Ctrl+L redraws",
        "Esc Esc stops the turn",
        "Ctrl+Q quits at once",
        "F3 lists background commands",
        "!cmd runs a shell command",
        "PgUp/PgDn scrolls",
        "Home/End jumps",
        "End follows new output",
        "Shift+Up/Down jumps between user messages",
        "click a tool block to expand it",
        "click a sub-agent to jump to its agent call",
        "Commands",
    ];
    let mut at = 0;
    for line in ordered {
        let found = help[at..].find(line).unwrap_or_else(|| {
            panic!("{line:?} should come next after byte {at}:\n{help}");
        });
        at += found + line.len();
    }
}

/// A frame held back by message pacing is not lost: the wait wakes when it is
/// due even with no input, message or animation to wake it.
#[tokio::test]
async fn a_deferred_frame_wakes_the_event_wait_when_due() {
    use std::time::{
        Duration,
        Instant,
    };
    let mut h = Harness::new(vec![]).await;
    let mut events = futures_util::stream::pending();
    // An hour-long ticker, its immediate first tick consumed: only the deferred
    // frame can end this wait.
    let mut ticker = tokio::time::interval(Duration::from_secs(3600));
    ticker.tick().await;
    let due = Instant::now() + Duration::from_millis(50);
    let wake = tokio::time::timeout(
        Duration::from_secs(5),
        crate::tui::wait_for_event_until(&h.app, &mut events, &mut h.rx, &mut ticker, Some(due)),
    )
    .await
    .expect("the deferred frame must wake the wait");
    assert!(matches!(wake, crate::tui::Wake::Animation));
    assert!(Instant::now() >= due, "woke before the frame was due");
}

/// How far past a frame's start the pulse test pins the loader's clock: enough
/// that a draw has to stall most of a frame before the side of the boundary it
/// lands on changes.
const FRAME_SLACK_MS: u64 = 10;

/// The colour pulse belongs to the active loader row alone: three ticks apart it
/// paints the working row in different colours, while the settled activity
/// summary and its listed member row keep every colour they had.
#[tokio::test]
async fn the_working_row_pulses_while_settled_rows_keep_their_colour() {
    use std::time::{
        Duration,
        Instant,
    };
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    // A settled thought behind its summary, and a settled reply below it.
    h.app.push_entry(Entry::now(EntryKind::Reasoning {
        text: "SETTLED-THOUGHT".into(),
        took_ms: Some(92_000),
    }));
    h.app.push_entry(Entry::assistant("the answer"));
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);

    // List the section so its member row is on screen too.
    let _ = h.frame();
    let head =
        hrdr_transcript::activity_section_head(h.app.transcript(), 0).expect("a section head");
    let summary_row = h
        .app
        .tool_hits
        .iter()
        .find(|(_, target)| *target == crate::ui::ChunkTarget::SectionSummary(head))
        .map(|(rect, _)| rect.y)
        .expect("the section summary has a clickable rect");
    click_at(&mut h.app, 2, summary_row);

    // Draw one frame at a pinned animation tick: the turn's own wall clock is
    // the loader's clock, so pinning its start pins the frame index. The pin
    // lands just after the frame's start and the two frames sample ticks three
    // apart, so a stalled draw has to slip three frames — not one — before the
    // two frames could paint the same band.
    let frame_at = |h: &mut Harness, tick: u64| -> Buffer {
        let millis = tick * crate::ui::SPINNER_FRAME_MS + FRAME_SLACK_MS;
        h.app.registry.update(hrdr_agent::MAIN_KEY, |entry| {
            entry.turn.started = Some(Instant::now() - Duration::from_millis(millis));
        });
        h.frame()
    };
    let first = frame_at(&mut h, 42);
    let next = frame_at(&mut h, 45);

    let row_with = |buf: &Buffer, needle: &str| -> u16 {
        (0..buf.area.height)
            .find(|&y| {
                (0..buf.area.width)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap_or_else(|| panic!("no row with {needle:?} in:\n{}", buffer_to_string(buf)))
    };
    let row_fgs = |buf: &Buffer, y: u16| -> Vec<Color> {
        (0..buf.area.width)
            .filter_map(|x| buf.cell(Position::new(x, y)).map(|c| c.fg))
            .collect()
    };
    // The cells a row itself painted: before its first glyph and past its last
    // the row is the buffer default, which no assertion about the row's colours
    // should count (a padded row starts with background-only cells too).
    let painted_fgs = |buf: &Buffer, y: u16| -> Vec<Color> {
        row_fgs(buf, y)
            .into_iter()
            .skip_while(|&fg| fg == Color::Reset)
            .take_while(|&fg| fg != Color::Reset)
            .collect()
    };

    let working = row_with(&first, "waiting for test-model");
    assert_eq!(
        working,
        row_with(&next, "waiting for test-model"),
        "the working row sits on the same screen row in both frames"
    );
    let first_fgs = painted_fgs(&first, working);
    assert!(
        first_fgs.len() > 1 && first_fgs.iter().any(|&fg| fg != first_fgs[0]),
        "the band shows on the working row in one frame: {first_fgs:?}"
    );
    assert_ne!(
        first_fgs,
        painted_fgs(&next, working),
        "the working row's colours move with the tick"
    );

    // Settled work: the activity summary and its listed member row keep their
    // colours frame to frame.
    for needle in ["Thought for 1m 32s", "▸ thinking — SETTLED-THOUGHT"] {
        let row = row_with(&first, needle);
        assert_eq!(row, row_with(&next, needle), "{needle:?} holds its row");
        let before = painted_fgs(&first, row);
        assert!(
            before.len() >= needle.chars().count(),
            "{needle:?} painted cells to compare: {before:?}"
        );
        assert_eq!(before, painted_fgs(&next, row), "{needle:?} does not pulse");
    }
}
