//! The session header: logo, live details, banners and scrollback pruning of it.

use super::*;

#[tokio::test]
async fn idle_logo_redraws_on_timer_only_while_its_glyphs_are_visible() {
    use crate::tui::{
        Wake,
        wait_for_event,
    };
    use std::time::{
        Duration,
        Instant,
    };

    let mut h = Harness::new(vec![]).await;
    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    let mut events = futures_util::stream::pending();
    // The ticker schedules from its creation, so measure the periodic wakes
    // from here too; a slow setup draw must not shorten the measured span.
    let ticker_started = Instant::now();
    let mut ticker = tokio::time::interval(Duration::from_millis(ui::SPINNER_FRAME_MS));
    let deadline = Duration::from_secs(3);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(h.app.logo_visible);

    // Consume the interval's immediate first tick before measuring periodic
    // redraws. Both input sources stay pending throughout these waits.
    assert!(matches!(
        tokio::time::timeout(
            deadline,
            wait_for_event(&h.app, &mut events, &mut h.rx, &mut ticker)
        )
        .await
        .expect("visible logo must wake the production event wait"),
        Wake::Animation
    ));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let logo_colors = |buf: &Buffer| {
        buf.content
            .chunks(buf.area.width as usize)
            .flat_map(|row| &row[..row.len() - 1])
            .filter(|cell| cell.symbol() == "█")
            .map(|cell| cell.fg)
            .collect::<Vec<_>>()
    };
    let initial = logo_colors(term.backend().buffer());
    assert!(
        !initial.is_empty(),
        "the draw must contain actual logo cells"
    );
    let loop_started = Instant::now();
    let mut draws = 0;
    let mut changed = false;
    while loop_started.elapsed() < deadline && (draws < 2 || !changed) {
        assert!(matches!(
            tokio::time::timeout(
                deadline,
                wait_for_event(&h.app, &mut events, &mut h.rx, &mut ticker)
            )
            .await
            .expect("periodic animation wake without keyboard input"),
            Wake::Animation
        ));
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        draws += 1;
        if draws == 2 {
            // The second periodic redraw is due two frames after the ticker's
            // creation; a busy timer would shorten this span.
            assert!(ticker_started.elapsed() >= Duration::from_millis(2 * ui::SPINNER_FRAME_MS));
        }
        changed |= logo_colors(term.backend().buffer()) != initial;
    }
    assert!(
        draws >= 2 && changed,
        "periodic draws must change logo foregrounds"
    );

    h.app
        .push_entry(Entry::now(EntryKind::Notice("offscreen\n".repeat(80))));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(!h.app.logo_visible);
    assert!(logo_colors(term.backend().buffer()).is_empty());
    assert!(
        tokio::time::timeout(
            Duration::from_millis(ui::SPINNER_FRAME_MS * 3),
            wait_for_event(&h.app, &mut events, &mut h.rx, &mut ticker),
        )
        .await
        .is_err(),
        "an offscreen logo must not wake the loop"
    );

    // Existing non-logo animations still enable the same timer wait: a
    // compaction does. An `in_progress` todo with no turn behind it does not —
    // its mark is still now, and a still mark needs no redraw.
    h.app
        .registry
        .update(hrdr_agent::MAIN_KEY, |e| e.compacting = true);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(!h.app.logo_visible);
    assert!(matches!(
        tokio::time::timeout(
            deadline,
            wait_for_event(&h.app, &mut events, &mut h.rx, &mut ticker)
        )
        .await
        .expect("a compaction wakes the loop"),
        Wake::Animation
    ));

    h.app
        .registry
        .update(hrdr_agent::MAIN_KEY, |e| e.compacting = false);
    *h.app.todos.lock().unwrap() = vec![hrdr_agent::Todo {
        id: 1,
        content: "working".into(),
        status: "in_progress".into(),
        evidence: None,
        waits_on: None,
    }];
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(!h.app.logo_visible);
    assert!(
        tokio::time::timeout(
            Duration::from_millis(ui::SPINNER_FRAME_MS * 3),
            wait_for_event(&h.app, &mut events, &mut h.rx, &mut ticker),
        )
        .await
        .is_err(),
        "an idle in_progress todo must not wake the loop"
    );
    h.app.todos.lock().unwrap().clear();
    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(h.app.logo_visible, "scrolling back restores eligibility");
    let mut empty = Terminal::new(TestBackend::new(0, 0)).unwrap();
    empty.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        !h.app.logo_visible,
        "an empty frame clears the previous visibility"
    );
}

/// The header's rows are mapped by hand for the logo's animation eligibility,
/// and in the compact style a block's first row IS its first body row (no top
/// pad row). One logo row over a header whose details column runs much taller
/// puts the logo's last row and the header's last row far apart, so counting a
/// pad row below the first body row reports the logo still on screen after its
/// only glyph row has scrolled away.
#[tokio::test]
async fn a_compact_header_maps_its_logo_rows_from_its_first_row() {
    let _env = shared_data_home();
    let tmp = tempfile::tempdir().unwrap();
    let config = hrdr_agent::AgentConfig {
        model: "local://test-model".parse().unwrap(),
        cwd: tmp.path().to_path_buf(),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        glyph_mode: Some("unicode".to_string()),
        color: Some("always".to_string()),
        layout: Some("compact".to_string()),
        ..Default::default()
    };
    // A one-row logo: the header still has its details rows below it.
    let mut app = App::new(config, ui, "██").unwrap();
    app.transcript_mut()
        .retain(|e| matches!(e.kind, EntryKind::Header));
    app.push_entry(Entry::now(EntryKind::Notice("filler\n".repeat(40))));
    assert_eq!(app.logo.lines().count(), 1, "a one-row logo");

    // A viewport shorter than the header, so its rows scroll past it.
    let mut term = Terminal::new(TestBackend::new(90, 3)).unwrap();
    term.draw(|f| ui::draw(f, &mut app)).unwrap();
    let max_scroll = app.max_scroll as usize;
    assert!(
        max_scroll > 1,
        "the transcript scrolls past the header: max_scroll {max_scroll}"
    );

    // Walk the viewport's top row down the whole transcript: the model's
    // `logo_visible` has to agree with what the frame paints — a logo glyph in
    // the transcript's columns, the scrollbar's own thumb excluded — at every
    // position.
    let mut painted_seen = 0usize;
    let mut unpainted_seen = 0usize;
    for from_top in 0..=max_scroll {
        app.scroll_offset = max_scroll - from_top;
        term.draw(|f| ui::draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let painted = (0..app.transcript_height).any(|y| {
            (0..buf.area.width.saturating_sub(1)).any(|x| {
                buf.cell(Position::new(x, y))
                    .is_some_and(|c| c.symbol() == "█")
            })
        });
        assert_eq!(
            app.logo_visible,
            painted,
            "viewport from row {from_top}: the logo model must match the painted logo:\n{}",
            buffer_to_string(buf)
        );
        if painted {
            painted_seen += 1;
        } else {
            unpainted_seen += 1;
        }
    }
    assert!(
        painted_seen > 0 && unpainted_seen > 0,
        "the walk saw the logo on screen ({painted_seen} rows) and off it ({unpainted_seen})"
    );
}

#[tokio::test]
async fn idle_logo_overlays_do_not_suppress_production_wait() {
    use crate::tui::{
        Wake,
        wait_for_event,
    };
    use std::time::Duration;

    let mut h = Harness::new(vec![]).await;
    let mut events = futures_util::stream::pending();
    let mut ticker = tokio::time::interval(Duration::from_millis(ui::SPINNER_FRAME_MS));
    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let glyphs = |buf: &Buffer| {
        buf.content
            .chunks(buf.area.width as usize)
            .flat_map(|row| &row[..row.len() - 1])
            .filter(|cell| cell.symbol() == "█")
            .count()
    };
    assert!(glyphs(term.backend().buffer()) > 0);
    h.type_str("/help");
    h.press(KeyCode::Enter);
    assert!(h.app.popup.is_some());
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert_eq!(glyphs(term.backend().buffer()), 0);
    // Consume the interval's immediate first tick so the waits below exercise
    // the periodic wake rather than the tick already ready at creation.
    ticker.tick().await;
    assert!(matches!(
        tokio::time::timeout(
            Duration::from_secs(3),
            wait_for_event(&h.app, &mut events, &mut h.rx, &mut ticker),
        )
        .await
        .expect("a fully covered above-fold logo must wake the production wait"),
        Wake::Animation
    ));
    assert!(h.app.logo_visible);

    // Overlay symbols do not change the transcript's animation eligibility.
    h.app.popup.as_mut().unwrap().text = "█".repeat(82).repeat(20);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(glyphs(term.backend().buffer()) > 0);
    assert!(h.app.logo_visible);
    assert!(matches!(
        tokio::time::timeout(
            Duration::from_secs(3),
            wait_for_event(&h.app, &mut events, &mut h.rx, &mut ticker),
        )
        .await
        .expect("same-symbol overlays must not suppress the production timer"),
        Wake::Animation
    ));

    // A full-page popup covers the logo on a wide frame too — the page is the
    // whole transcript area, not a centered box — and the overlay still does
    // not suppress the animation eligibility the production wait runs on.
    let mut wide = Terminal::new(TestBackend::new(140, 30)).unwrap();
    h.app.popup.as_mut().unwrap().text = "overlay".into();
    wide.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert_eq!(glyphs(wide.backend().buffer()), 0);
    assert!(h.app.logo_visible);
    assert!(matches!(
        tokio::time::timeout(
            Duration::from_secs(3),
            wait_for_event(&h.app, &mut events, &mut h.rx, &mut ticker),
        )
        .await
        .expect("a page covering the logo must not suppress the production timer"),
        Wake::Animation
    ));
    h.app.popup = None;
    wide.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(glyphs(wide.backend().buffer()) > 0);
}

#[tokio::test]
async fn logo_visibility_excludes_details_whitespace_and_clipped_columns() {
    let mut h = Harness::new(vec![]).await;
    h.app.logo = "██";
    h.app
        .push_entry(Entry::now(EntryKind::Notice("tail\n".repeat(80))));
    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(h.app.logo_visible);
    h.app.scroll_offset = h.app.max_scroll - 2;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(buffer_to_string(term.backend().buffer()).contains("provider"));
    assert!(!h.app.logo_visible, "header details are not logo glyphs");

    h.app.scroll_offset = h.app.max_scroll;
    h.app.logo = "   ";
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(!h.app.logo_visible, "whitespace cannot animate");
    h.app.logo = TEST_LOGO;
    for (width, visible) in [(2, false), (8, true)] {
        let mut narrow = Terminal::new(TestBackend::new(width, 30)).unwrap();
        h.app.scroll_offset = usize::MAX;
        narrow.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        assert_eq!(h.app.logo_visible, visible, "width {width}");
    }
}

/// A new session opens with the banner: an animated logo on the left and the
/// session's details (model, provider, cwd) on the right, all inside one block.
#[tokio::test]
async fn a_new_session_opens_with_the_header_banner() {
    let mut h = Harness::new(vec![]).await;
    assert!(
        matches!(h.app.transcript()[0].kind, EntryKind::Header),
        "the header is the transcript's first entry"
    );

    // The harness runs in a temp dir, and macOS hands out long `/var/folders/…`
    // paths that push the cwd's value onto a wrapped row of its own — which the
    // column check below can't read. Pin it short so the row stays one line.
    h.app.dir = "/w".into();

    let mut term = Terminal::new(TestBackend::new(64, 32)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());

    assert!(
        screen.contains("███████ ██████"),
        "logo art rendered:\n{screen}"
    );
    assert!(
        screen.contains("model    test-model"),
        "model shown:\n{screen}"
    );
    assert!(screen.contains("provider"), "provider shown:\n{screen}");
    assert!(screen.contains("cwd"), "cwd shown:\n{screen}");
    assert!(
        screen.contains(concat!("version  ", env!("CARGO_PKG_VERSION"))),
        "version shown:\n{screen}"
    );

    // Every detail value starts at the same screen column — the version's too.
    //
    // Regression: the version rendered as a `hrdr v0.2.8` title rather than a
    // `key value` row, so its value sat several columns left of the others.
    let value_col = |key: &str| -> usize {
        let line = screen
            .lines()
            .find(|l| l.contains(key))
            .unwrap_or_else(|| panic!("no {key} row in:\n{screen}"));
        let after = &line[line.find(key).unwrap() + key.len()..];
        // Screen column of the value's first non-space character.
        line.chars().count() - after.trim_start().chars().count()
    };
    let cols: Vec<usize> = ["version", "model", "provider", "cwd"]
        .iter()
        .map(|k| value_col(k))
        .collect();
    assert!(
        cols.iter().all(|c| *c == cols[0]),
        "detail values are not aligned (value columns {cols:?}):\n{screen}"
    );
}

/// A jailed session says so in the header: the mode a reader cannot otherwise
/// infer from a screen that looks like any other. Every other mode leaves the
/// row out.
#[tokio::test]
async fn a_jailed_session_says_so_in_the_header() {
    let mut jailed = Harness::jailed(vec![]).await;
    jailed.app.dir = "/w".into();
    // The row needs the whole details column: logo + gap + key + value.
    let mut term = Terminal::new(TestBackend::new(90, 32)).unwrap();
    term.draw(|f| ui::draw(f, &mut jailed.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("sandbox  jail (read-only, no shell)"),
        "the jail row renders:\n{screen}"
    );

    let mut free = Harness::new(vec![]).await;
    free.app.dir = "/w".into();
    term.draw(|f| ui::draw(f, &mut free.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        !screen.contains("jail (read-only, no shell)"),
        "no jail row outside jail:\n{screen}"
    );
}

/// The logo animation advances with the wall clock.
///
/// Regression: `hjkl_splash` reads its clock from an anchor, and rebuilding the
/// `Splash` per frame with `Instant::now()` pins the tick at 0 — the art would
/// render, but the highlight would never move.
#[tokio::test]
async fn the_header_logo_animates_across_frames() {
    let mut h = Harness::new(vec![]).await;
    let render = |app: &mut App| {
        let mut term = Terminal::new(TestBackend::new(64, 32)).unwrap();
        term.draw(|f| ui::draw(f, app)).unwrap();
        let buf = term.backend().buffer();
        // The animation shows up as per-cell foreground colors over the art.
        (0..32u16)
            .flat_map(|y| (0..30u16).map(move |x| (x, y)))
            .map(|(x, y)| buf.cell(Position::new(x, y)).unwrap().fg)
            .collect::<Vec<_>>()
    };

    let first = render(&mut h.app);
    // Longer than the splash's default 120ms tick period.
    tokio::time::sleep(std::time::Duration::from_millis(260)).await;
    let later = render(&mut h.app);
    assert_ne!(first, later, "the trail did not move between frames");
}

/// `/clear` starts a new session, so it opens with the banner again.
#[tokio::test]
async fn clearing_reseeds_the_header() {
    let mut h = Harness::new(vec![]).await;
    h.submit("hi").await;
    h.app.clear_all();
    assert!(
        matches!(h.app.transcript()[0].kind, EntryKind::Header),
        "a cleared transcript opens with the header again"
    );
    assert_eq!(
        h.app
            .transcript()
            .iter()
            .filter(|e| matches!(e.kind, EntryKind::Header))
            .count(),
        1,
        "exactly one header"
    );
}

/// The header survives a save/resume like any other entry, and shows the
/// *current* model rather than the one recorded when it was written — it stores
/// no data of its own.
#[tokio::test]
async fn the_header_persists_and_shows_live_details() {
    let entry = Entry::header();
    let json = serde_json::to_string(&entry).unwrap();
    assert!(json.contains(r#""kind":"header""#), "{json}");
    // Times persist as whole unix seconds.
    let back: Entry = serde_json::from_str(&json).unwrap();
    assert_eq!(back.kind, entry.kind, "round-trips");
    assert_eq!(back.time.as_second(), entry.time.as_second());

    let mut h = Harness::new(vec![]).await;
    h.app.state_mut().usage.context_window = Some(u32::MAX);
    let state = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: "local://restored-model".parse().unwrap(),
        messages: vec![hrdr_agent::Message::system("sys")],
        transcript: vec![Entry::header()],
        usage: hrdr_app::SessionUsage {
            context_window: Some(u32::MAX),
            ..Default::default()
        },
        ..Default::default()
    };
    h.app
        .apply_session("s".to_string(), hrdr_app::Session::new(state));
    // The chrome follows the agent, never leads it: let the repoint land.
    h.settle_switch().await;
    // `apply_session` reports the endpoint move as a toast, which renders over
    // the header's details column — drop it so the details are visible.
    h.app.toasts = hjkl_holler::HollerBus::new();

    let mut term = Terminal::new(TestBackend::new(64, 32)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("model    restored-model"),
        "details read live session state:\n{screen}"
    );
}

/// A viewport too narrow for both columns drops the details rather than
/// overflowing the block (or panicking).
#[tokio::test]
async fn a_narrow_viewport_drops_the_header_details() {
    let mut h = Harness::new(vec![]).await;
    // Too narrow for both columns. The wrapped welcome text pushes the header
    // off the top, so draw once to measure, scroll to the top, then draw again.
    let mut term = Terminal::new(TestBackend::new(30, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());

    assert!(
        screen.contains("█████"),
        "the logo still renders:\n{screen}"
    );
    assert!(!screen.contains("model  "), "details dropped:\n{screen}");
}

/// The "follow output" and quit-confirm banners share one render path: same row
/// above the input pane, same bold centering — only their text and colors
/// differ. The quit confirmation takes the row when both would apply.
#[tokio::test]
async fn both_banners_render_through_the_same_path() {
    let mut h = Harness::new(vec![]).await;
    for i in 0..30 {
        h.app.push_entry(Entry::system(format!("filler {i}")));
    }

    let mut term = Terminal::new(TestBackend::new(50, 20)).unwrap();
    let cell = |term: &Terminal<TestBackend>, x: u16, y: u16| {
        let c = term.backend().buffer().cell(Position::new(x, y)).unwrap();
        (c.fg, c.bg, c.modifier)
    };
    let label = |term: &Terminal<TestBackend>, rect: crate::app::HitRect| -> String {
        let buf = term.backend().buffer();
        (rect.x..rect.x + rect.w)
            .filter_map(|x| {
                buf.cell(Position::new(x, rect.y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };

    // Scrolled up: the END banner, in the warn colors.
    h.app.scroll_offset = 5;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let follow = h.app.end_button.expect("the END banner is drawn");
    assert!(label(&term, follow).contains("Press END"));
    let (fg, bg, m) = cell(&term, follow.x + 1, follow.y);
    assert_eq!((fg, bg), (Color::Black, h.app.theme.warn));
    assert!(m.contains(ratatui::style::Modifier::BOLD), "bold");

    // Arming the quit takes the same row, in the error colors, flanked by its
    // icon, and is not clickable.
    h.app.quit_armed = true;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        h.app.end_button.is_none(),
        "the quit banner isn't clickable"
    );
    let screen = buffer_to_string(term.backend().buffer());
    let quit_row: String = (0..50)
        .filter_map(|x| {
            term.backend()
                .buffer()
                .cell(Position::new(x, follow.y))
                .map(|c| c.symbol().to_string())
        })
        .collect();
    let at = quit_row
        .find("Press Ctrl+C again to quit")
        .unwrap_or_else(|| panic!("the quit banner takes the follow banner's row:\n{screen}"));
    // The icon flanks the label on both sides.
    assert!(
        quit_row.contains("● Press Ctrl+C again to quit ●"),
        "the icon flanks the label: {quit_row:?}"
    );
    // Sample the quit banner's own cells — it is a different width, so it is
    // centered on different columns. Which of the page and white won the pick
    // is the theme's business — the test holds the painted pair to the line
    // instead: the banner sits on the error colour and its text clears 4.5:1
    // there, whatever colour that text turned out to be.
    let (fg, bg, m) = cell(&term, at as u16, follow.y);
    assert_eq!(bg, h.app.theme.error, "the banner sits on the error colour");
    let (Color::Rgb(fg_r, fg_g, fg_b), Color::Rgb(err_r, err_g, err_b)) = (fg, bg) else {
        panic!("the default theme's banner is RGB, got {fg:?} on {bg:?}");
    };
    assert!(
        crate::contrast::contrast_ratio((fg_r, fg_g, fg_b), (err_r, err_g, err_b))
            >= crate::contrast::MIN_TEXT_CONTRAST,
        "the banner text clears the line on the error colour"
    );
    assert!(m.contains(ratatui::style::Modifier::BOLD), "bold");
}

/// The scrollback cap evicts the oldest *conversation* entries but must never
/// touch the intro block (`Entry::header()` + the welcome/config `Notice`s
/// pushed in `App::new`) — that banner should survive no matter how long the
/// session runs.
///
/// Regression: `prune_scrollback` counted leading `EntryKind::System`
/// entries as the protected head, but the intro is `Header` + `Notice`, so
/// `head` was always 0 and the welcome banner was the very first thing
/// evicted once the transcript grew past the cap.
#[tokio::test]
async fn pruning_keeps_the_header_banner_not_a_leading_system_entry() {
    let mut h = Harness::new(vec![]).await;
    h.app.panes.set_scrollback(5);
    assert!(
        matches!(h.app.transcript()[0].kind, EntryKind::Header),
        "the header opens every session"
    );

    for i in 0..20 {
        h.app.push_entry(Entry::system(format!("entry {i}")));
    }

    assert!(
        matches!(h.app.transcript()[0].kind, EntryKind::Header),
        "the header banner must survive pruning: {:?}",
        h.app.transcript()[0].kind
    );
    assert!(
        h.app.transcript().len() <= 5,
        "the scrollback cap is enforced"
    );
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::System(s) if s == "entry 0")),
        "the oldest conversation entry was evicted"
    );
    assert!(
        h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::System(s) if s == "entry 19")),
        "the newest conversation entry is kept"
    );
}
