//! The documentation screenshots: the two TUI scenes rendered from the real
//! app at a fixed terminal size, written out as styled-screen JSON for
//! `scripts/screenshots.sh` to paint into PNGs with the hub's Playwright
//! Chromium.
//!
//! Ignored, and silent unless `HRDR_SCREENSHOT_DIR` names a directory, so a
//! plain `cargo test -- --ignored` writes nothing. The script runs both by
//! name and reads the two files back.

use std::path::{
    Path,
    PathBuf,
};

use super::*;

/// The terminal width the captures are laid out for: room for the header's
/// details column beside the logo, the status line, and lines that do not wrap
/// where the scene's prose would.
const CAPTURE_COLS: u16 = 120;

/// Each scene's height: enough rows that nothing of it scrolls out of view —
/// the header at the top and the status line at the bottom both show.
const TUI_SCENE_ROWS: u16 = 59;
const SUBAGENTS_SCENE_ROWS: u16 = 50;

/// The session's name, against the working directory of the scene's project.
const DEMO_SESSION: &str = "fix-retry-backoff";
const DEMO_CWD: &str = "/home/dev/hrdr";

/// Where the captures go: `$HRDR_SCREENSHOT_DIR`, or nothing to do.
fn capture_dir() -> Option<PathBuf> {
    std::env::var_os("HRDR_SCREENSHOT_DIR").map(PathBuf::from)
}

/// A project directory named like the scene's working directory, so the header,
/// the session name and any command the scripted model runs all agree.
fn demo_project() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().expect("temp project root");
    let project = root.path().join("hrdr");
    std::fs::create_dir_all(project.join("tests")).expect("project tests dir");
    (root, project)
}

/// The script the scene's failing-test command runs: a real shell test that
/// fails on the same assertion the model explains, printed the way a test
/// runner reports it.
const FAILING_TEST_SCRIPT: &str = "\
#!/bin/sh
# The retry backoff test: the first retry must wait out the base delay.
echo 'running 2 tests'
echo 'test backoff_scales_with_attempt ... ok'
echo 'test first_retry_waits ... FAILED'
echo
echo 'failures:'
echo
echo '---- first_retry_waits stdout ----'
echo 'assertion `left == right` failed'
echo '  left: 0ms'
echo ' right: 100ms'
echo
echo 'test result: FAILED. 1 passed; 1 failed'
exit 1
";

/// The scene's session counters: the numbers a session of this shape shows in
/// the status line and in its turn's stats line. They arrive as the provider's
/// own usage report for a round, which is how the real counters are fed.
fn seed_usage(h: &mut Harness) {
    h.inject(hrdr_agent::AgentEvent::Usage {
        prompt_tokens: 12_460,
        completion_tokens: 807,
        decode_ms: 4_800,
        cached_prompt_tokens: Some(9_216),
        cache_creation_tokens: None,
        reasoning_tokens: Some(320),
        cost_usd: Some(0.0731),
        session_cost_usd: Some(0.4137),
        cost_partial: false,
        rate_limits: None,
        quota: None,
    });
}

/// The session's name and working directory, as a session opened in that
/// directory shows them.
fn name_session(app: &mut App, name: &str) {
    app.dir = DEMO_CWD.to_string();
    let state = app.state_mut();
    state.name = name.to_string();
    state.cwd = DEMO_CWD.to_string();
}

/// Drop the transient toasts a save puts on screen: they are the app's own
/// "this just happened" chrome, and a capture is of the session, not of the
/// moment the test wrote it down.
fn clear_toasts(h: &mut Harness) {
    h.app.toasts = hjkl_holler::HollerBus::new();
}

/// The screen row `needle` renders on, in a capture terminal `rows` tall.
fn row_of(h: &mut Harness, rows: u16, needle: &str) -> u16 {
    let text = render_capture(h, rows);
    let screen = buffer_to_string(&text);
    screen
        .lines()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("no screen row carries {needle:?}:\n{screen}")) as u16
}

/// The screen row whose content starts with `prefix` once trimmed — for a row a
/// scene has no other way to name, like the activity section's summary before
/// anything in it settles: that one carries its neutral `·` mark and whatever
/// the live tail says at the moment of the capture.
fn prefix_row_of(h: &mut Harness, rows: u16, prefix: &str) -> u16 {
    let buf = render_capture(h, rows);
    (0..rows)
        .find(|&y| content_row(&buf, y).trim().starts_with(prefix))
        .unwrap_or_else(|| {
            panic!(
                "no screen row starts with {prefix:?}:\n{}",
                buffer_to_string(&buf)
            )
        })
}

/// One row's text as the reader sees it, without the rightmost column the
/// transcript's scrollbar paints over.
fn content_row(buf: &Buffer, y: u16) -> String {
    (0..buf.area.width.saturating_sub(1))
        .filter_map(|x| {
            buf.cell(Position::new(x, y))
                .map(|c| c.symbol().to_string())
        })
        .collect()
}

/// Click the clickable block `needle` renders on: the frame publishes a hit rect
/// per block, so the click lands where the app itself hit-tests rather than on a
/// guessed column — the click a reader makes, so the scene shows what the app
/// itself opens.
fn click_row(h: &mut Harness, rows: u16, needle: &str) {
    let row = row_of(h, rows, needle);
    click_block(h, row);
}

/// [`click_row`] for a block named by the prefix its row starts with.
fn click_prefix_row(h: &mut Harness, rows: u16, prefix: &str) {
    let row = prefix_row_of(h, rows, prefix);
    click_block(h, row);
}

/// Click screen row `row` inside the block the frame published there: the hit
/// rect names the block, and the pane's own content band names the first column
/// a press resolves from — a press on the block's left border column is only a
/// selection anchor, never the block's click.
fn click_block(h: &mut Harness, row: u16) {
    let rect = h
        .app
        .tool_hits
        .iter()
        .map(|(rect, _)| rect)
        .chain(h.app.row_hits.iter().map(|(rect, _)| rect))
        .find(|rect| row >= rect.y && row < rect.y.saturating_add(rect.h))
        .copied()
        .unwrap_or_else(|| panic!("no clickable block covers screen row {row}"));
    let column = rect.x.max(h.app.transcript_rect.x);
    assert!(
        rect.contains(column, row),
        "the content band's first column ({column}) is outside the block's hit \
         rect ({},{} {}x{})",
        rect.x,
        rect.y,
        rect.w,
        rect.h
    );
    click_at(&mut h.app, column, row);
}

/// Assert the screen carries `needle`, quoting the whole screen when it does
/// not — the claim `what` says the scene should show.
fn screen_carries(h: &mut Harness, rows: u16, needle: &str, what: &str) {
    let screen = buffer_to_string(&render_capture(h, rows));
    assert!(screen.contains(needle), "{what}:\n{screen}");
}

/// One frame of the app in a capture terminal `rows` tall.
fn render_capture(h: &mut Harness, rows: u16) -> Buffer {
    let mut term = Terminal::new(TestBackend::new(CAPTURE_COLS, rows)).expect("test terminal");
    term.draw(|f| ui::draw(f, &mut h.app)).expect("draw frame");
    term.backend().buffer().clone()
}

/// Render the app to a capture terminal and write the styled screen to
/// `dir/name`, printing the plain text alongside for a reader of the script's
/// output.
fn capture(h: &mut Harness, dir: &Path, name: &str, rows: u16) {
    let buf = render_capture(h, rows);
    // The scene has to fit: nothing of the transcript scrolled off the top, and
    // the session header still on screen. Either one failing means the height
    // constant and the scene have drifted apart.
    let screen = buffer_to_string(&buf);
    assert_eq!(
        h.app.max_scroll, 0,
        "the scene is taller than its {rows} rows, so its top is scrolled off:\n{screen}"
    );
    assert!(
        h.app.logo_visible,
        "the session header scrolled off the top of the {rows} rows:\n{screen}"
    );
    let captured = screen_json(&buf, &h.app.theme);
    std::fs::create_dir_all(dir).expect("create the screenshot directory");
    std::fs::write(dir.join(name), captured).expect("write the capture");
    println!("{screen}");
}

/// The captured buffer as JSON: the screen's rows, each a run of spans that
/// share a style, with the theme's default colours for the cells that paint
/// none (hrdr paints no page of its own — the terminal's own shows through).
fn screen_json(buf: &Buffer, theme: &crate::theme::Theme) -> String {
    let mut rows: Vec<serde_json::Value> = Vec::new();
    for y in 0..buf.area.height {
        let mut spans: Vec<serde_json::Value> = Vec::new();
        let mut text = String::new();
        let mut style = None;
        for x in 0..buf.area.width {
            let cell = buf
                .cell(Position::new(x, y))
                .expect("every cell of the capture area exists");
            let symbol = cell.symbol();
            // The renderer gives every character a cell of its own, so a cell
            // holding more than one character (or none) would shift the row.
            // A wide glyph's second cell holds nothing: it is emitted as a
            // blank, which is the column the glyph itself spills over.
            assert!(
                symbol.chars().count() <= 1,
                "the cell at ({x}, {y}) holds {symbol:?}, which is not one character"
            );
            let cell_style = (cell.fg, cell.bg, cell.modifier);
            if style != Some(cell_style) {
                if let Some(style) = style {
                    spans.push(span_json(&text, style));
                    text.clear();
                }
                style = Some(cell_style);
            }
            text.push_str(if symbol.is_empty() { " " } else { symbol });
        }
        if let Some(style) = style {
            spans.push(span_json(&text, style));
        }
        rows.push(serde_json::Value::Array(spans));
    }
    let screen = serde_json::json!({
        "cols": buf.area.width,
        "rows": buf.area.height,
        "default_fg": color_json(theme.assistant),
        "default_bg": theme.background.and_then(color_json),
        "lines": rows,
    });
    serde_json::to_string(&screen).expect("the screen serializes")
}

/// One span of the captured screen: its text and the style the frame painted
/// it in.
fn span_json(
    text: &str,
    (fg, bg, modifier): (Color, Color, ratatui::style::Modifier),
) -> serde_json::Value {
    let mut span = serde_json::Map::new();
    span.insert("text".to_string(), text.into());
    if let Some(fg) = color_json(fg) {
        span.insert("fg".to_string(), fg);
    }
    if let Some(bg) = color_json(bg) {
        span.insert("bg".to_string(), bg);
    }
    for (flag, name) in [
        (ratatui::style::Modifier::BOLD, "bold"),
        (ratatui::style::Modifier::DIM, "dim"),
        (ratatui::style::Modifier::ITALIC, "italic"),
        (ratatui::style::Modifier::UNDERLINED, "underline"),
        (ratatui::style::Modifier::REVERSED, "reversed"),
        (ratatui::style::Modifier::CROSSED_OUT, "crossed_out"),
    ] {
        if modifier.contains(flag) {
            span.insert(name.to_string(), true.into());
        }
    }
    serde_json::Value::Object(span)
}

/// A cell colour as `#rrggbb`: `None` for `Reset`, which paints nothing and so
/// shows the terminal's own colour.
///
/// Anything but truecolour panics: the capture harness pins the frame to
/// truecolour (`ui.color = "always"` in its `UiConfig`), so a named or
/// 256-colour cell would mean that pin was lost and the frame's colours came
/// from a palette instead of the theme.
fn color_json(color: Color) -> Option<serde_json::Value> {
    match color {
        Color::Reset => None,
        Color::Rgb(r, g, b) => Some(format!("#{r:02x}{g:02x}{b:02x}").into()),
        other => panic!(
            "the capture expects a truecolour frame, but a cell was painted {other:?}: \
             pin the colour depth to truecolour in the harness or the scene"
        ),
    }
}

/// `docs/images/tui.png`: a demo session with a scripted model explaining a
/// failing test — the thought, the answer, the command that reproduces the
/// failure, and the explanation of it.
#[tokio::test]
#[ignore = "screenshot capture: run by scripts/screenshots.sh"]
async fn the_tui_screenshot_shows_a_failing_test_explained() {
    let Some(dir) = capture_dir() else {
        return;
    };
    let (_root, project) = demo_project();
    std::fs::write(
        project.join("tests/retry_backoff.test.sh"),
        FAILING_TEST_SCRIPT,
    )
    .expect("write the failing test script");

    let mut h = Harness::build_with(
        vec![
            MockReply::TextThenToolCall {
                reasoning: "Read the retry module and compare it with the failing \
                            assertion."
                    .to_string(),
                text: "I read `crates/hrdr-llm/src/retry.rs`. The backoff is computed \
                       from the **attempt index before** it is incremented, so the \
                       first retry waits `0ms`:\n\n- first retry: `0ms`\n- second \
                       retry: `100ms`\n\nI'll fix the ordering and re-run the test."
                    .to_string(),
                name: "shell".to_string(),
                args: r#"{"command":"sh tests/retry_backoff.test.sh","description":"run the retry backoff test"}"#
                    .to_string(),
            },
            MockReply::Text(
                "`first_retry_waits` wants `100ms` and got `0ms`: the delay is taken \
                 from the attempt counter before the counter is bumped. With the \
                 ordering fixed the retries wait `100ms`, `200ms` and `400ms`."
                    .to_string(),
            ),
        ],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |config| {
            config.cwd = project.clone();
            config.model = "go://deepseek-v4.1-flash".parse().expect("model ref");
            config.context_window = Some(200_000);
        },
    )
    .await;
    name_session(&mut h.app, DEMO_SESSION);
    h.submit("The retry backoff test fails intermittently on CI. Find the cause.")
        .await;
    clear_toasts(&mut h);
    // Open the command's section and its one member, as a reader would: the
    // summary, then the member row it lists. Each click has to open what it
    // names, or the scene is not the frame the capture claims.
    click_row(&mut h, TUI_SCENE_ROWS, "Ran 1 command");
    screen_carries(
        &mut h,
        TUI_SCENE_ROWS,
        "shell: sh tests",
        "the activity section did not list its member",
    );
    click_row(&mut h, TUI_SCENE_ROWS, "shell: sh tests");
    screen_carries(
        &mut h,
        TUI_SCENE_ROWS,
        "test result: FAILED",
        "the member's row did not open the shell card",
    );
    seed_usage(&mut h);
    capture(&mut h, &dir, "tui.json", TUI_SCENE_ROWS);
}

/// `docs/images/sub-agents.png`: a to-do list and two sub-agents working in
/// parallel — the main agent's `task` calls still open, both sub-agents
/// mid-turn, and the list of what is left to do.
#[tokio::test]
#[ignore = "screenshot capture: run by scripts/screenshots.sh"]
async fn the_tui_screenshot_shows_two_subagents_and_a_todo_list() {
    let Some(dir) = capture_dir() else {
        return;
    };
    let (_root, project) = demo_project();
    let mut h = Harness::build_with(
        vec![MockReply::Text(
            "Splitting it: one agent runs the retry tests, one reads the module.".to_string(),
        )],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |config| {
            config.cwd = project.clone();
            config.model = "go://deepseek-v4.1-flash".parse().expect("model ref");
            config.context_window = Some(200_000);
        },
    )
    .await;
    name_session(&mut h.app, "retry-backoff-fix");
    h.submit("Split the retry fix: run the tests and review the module in parallel.")
        .await;
    clear_toasts(&mut h);

    // The to-do list the session is tracking. Each item carries the reference
    // the panel prints (`#1` onwards), as the todo tools number them.
    *h.app.todos.lock().unwrap() = [
        ("run the retry tests", "in_progress"),
        ("review retry.rs", "in_progress"),
        ("fix the backoff ordering", "pending"),
        ("re-run the suite", "pending"),
        ("land the fix", "completed"),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (content, status))| hrdr_agent::Todo {
        content: content.to_string(),
        id: index as u64 + 1,
        status: status.to_string(),
        evidence: None,
        waits_on: None,
    })
    .collect();

    // Two delegated runs in flight: the `task` calls that started them are still
    // open on the main pane, and each sub-agent is mid-turn — the state a real
    // pair of parallel delegations shows. The mock model cannot hold a
    // sub-agent's turn open, so the registry carries it.
    const TASKS: [(&str, &str); 2] = [
        ("call-tests", "run the retry tests"),
        ("call-review", "review the retry module"),
    ];
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    for (index, (call_id, description)) in TASKS.iter().enumerate() {
        h.inject(hrdr_agent::AgentEvent::ToolStart {
            id: (*call_id).to_string(),
            name: "task".to_string(),
            args: serde_json::json!({
                "description": description,
                "prompt": format!("{description} and report back."),
            })
            .to_string(),
        });
        let key = 1 + index as u64;
        // The run was started by that call: the entry carries the id its
        // parent's `task` call recorded.
        let mut entry = subagent_entry(key, (*call_id).to_string(), true);
        entry.label = (*description).to_string();
        entry.model = "deepseek-v4.1-flash".to_string();
        h.app.registry.register(entry);
    }
    // The turn has been running a while, so the working row's clock is not the
    // instant the capture started.
    h.app.registry.update(hrdr_agent::MAIN_KEY, |entry| {
        let begun = std::time::Instant::now() - std::time::Duration::from_secs(12);
        entry.turn.started = Some(begun);
        entry.turn.started_at =
            Some(std::time::SystemTime::now() - std::time::Duration::from_secs(12));
    });
    // List the two runs under their section, as a reader would: nothing has
    // settled yet, so its summary row wears the neutral mark and the live tail
    // naming the newest member — `· ▸ Running task…` — and the rows below it
    // are what says the two calls are running.
    click_prefix_row(&mut h, SUBAGENTS_SCENE_ROWS, "·");
    screen_carries(
        &mut h,
        SUBAGENTS_SCENE_ROWS,
        "task:",
        "the activity section did not list its two running calls",
    );
    seed_usage(&mut h);
    capture(&mut h, &dir, "sub-agents.json", SUBAGENTS_SCENE_ROWS);
}
