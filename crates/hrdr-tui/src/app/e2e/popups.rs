//! Notice popups and the diagnostics hint.

use super::*;

/// A notice popup's scroll stops at the wrapped content's end: Down clamps to
/// the render pass's `max_scroll`, and PgDn/PgUp move one visible page.
#[tokio::test]
async fn notice_popup_scroll_clamps_to_the_wrapped_content() {
    let mut h = Harness::new(vec![]).await;
    // The last line is far wider than the popup, so it re-wraps into several
    // rows: the clamp has to count what the render actually wraps.
    let tail = "TAIL-MARKER";
    let log = (0..200)
        .map(|line| format!("line {line}"))
        .chain(std::iter::once(format!("{} {tail}", "wide ".repeat(120))))
        .collect::<Vec<_>>()
        .join("\n");
    push_background_command(&mut h, 9, "shell: yes", &log);
    h.submit("/background 9").await;
    h.render_h(30);
    let (max, page) = {
        let p = h.app.popup.as_ref().unwrap();
        (p.max_scroll, p.page)
    };
    assert!(max > 0, "the log is taller than the popup");
    assert!(page > 0);

    h.press(KeyCode::PageDown);
    assert_eq!(
        h.app.popup.as_ref().unwrap().scroll,
        page.min(max),
        "PgDn moves one page"
    );

    for _ in 0..(max as usize + 10) {
        h.press(KeyCode::Down);
    }
    assert_eq!(
        h.app.popup.as_ref().unwrap().scroll,
        max,
        "Down stops at the last page"
    );

    // At the clamp the last page is real content, not a blank page past the
    // end: the wrapped tail and the popup's own hint are on screen.
    let screen = h.render_h(30);
    assert!(
        screen.contains(tail),
        "the last page shows the wrapped tail: {screen}"
    );
    assert!(
        screen.contains("Esc to dismiss"),
        "the last page is not blank: {screen}"
    );

    h.press(KeyCode::PageUp);
    assert_eq!(
        h.app.popup.as_ref().unwrap().scroll,
        max.saturating_sub(page),
        "PgUp moves one page back"
    );
}

/// The notice popup is a full page over the transcript, not a floating box: it
/// covers every row above the status bar, carries a `[X]` at the right end of
/// its title row, and the status bar (its background count is a live control)
/// stays below it.
#[tokio::test]
async fn notice_popup_is_a_full_page_over_the_transcript() {
    let mut h = Harness::new(vec![MockReply::Text("TRANSCRIPT-MARKER".to_string())]).await;
    h.submit("say the marker").await;
    let before = h.render();
    assert!(
        before.contains("TRANSCRIPT-MARKER"),
        "the reply is in the transcript:\n{before}"
    );

    h.type_str("/cost");
    h.press(KeyCode::Enter);
    // Toasts paint over everything, including the page's top-right corner; clear
    // the turn's so the frame under test is the page itself.
    h.app.toasts = hjkl_holler::HollerBus::new();
    let screen = h.render();
    let rows: Vec<&str> = screen.lines().collect();
    let page_height = h.app.transcript_height as usize;

    assert!(
        screen.contains("tokens: ↑"),
        "the popup body renders:\n{screen}"
    );
    assert!(
        !screen.contains("TRANSCRIPT-MARKER"),
        "the page covers the transcript under it:\n{screen}"
    );
    // The page owns every row above the status bar: its ┃ edge runs through the
    // area's last row, and the next row down is the status bar, outside it.
    assert!(
        rows[page_height - 1].starts_with(crate::ui::BORDER_BAR),
        "the page reaches the bottom of the page area: {:?}",
        rows[page_height - 1]
    );
    assert!(
        !rows[page_height].starts_with(crate::ui::BORDER_BAR),
        "the page stops above the status bar: {:?}",
        rows[page_height]
    );
    // Title row: the heading on the left, `[X]` at the far right.
    let title_row = rows[1].trim_end();
    assert!(
        title_row.ends_with("[X]"),
        "the close button is at the title row's right end: {title_row:?}"
    );
    assert!(
        title_row.starts_with("┃ Usage"),
        "the /cost alias opens the unified Usage page: {title_row:?}"
    );
}

/// A full-page notice popup owns the whole page, composer included: the input
/// pane is neither laid out nor drawn while the page is open (its draft is
/// off-screen, no input rect is published), the page's body runs down to the
/// status bar whose live background count stays on screen, and Esc brings the
/// composer back with the draft intact.
#[tokio::test]
async fn a_notice_popup_hides_the_composer_until_esc() {
    let mut h = Harness::native().await;
    push_background_command(&mut h, 7, "shell: sleep 30", "started");
    h.app.editor.set_content("DRAFT-MARKER");
    let before = h.render();
    assert!(
        before.contains("DRAFT-MARKER"),
        "the draft is in the composer:\n{before}"
    );
    let input_h = h.app.input_rect.h;
    assert!(
        input_h > 0,
        "the composer is drawn while no modal owns the page"
    );
    let transcript_before = h.app.transcript_height;

    h.app.popup = Some(crate::app::NoticePopup::new("Usage\nbody-line".to_string()));
    let screen = h.render();
    let rows: Vec<&str> = screen.lines().collect();
    assert!(
        !screen.contains("DRAFT-MARKER"),
        "the composer's draft is hidden under the page:\n{screen}"
    );
    assert_eq!(
        h.app.input_rect.h, 0,
        "no input pane is laid out under the page"
    );
    assert_eq!(
        h.app.transcript_height,
        transcript_before + input_h + 1,
        "the page takes the composer's rows and its separator"
    );
    assert!(
        rows[h.app.transcript_height as usize - 1].starts_with(crate::ui::BORDER_BAR),
        "the page's edge runs down to the status bar: {:?}",
        rows[h.app.transcript_height as usize - 1]
    );
    assert!(
        h.app.background_button.is_some(),
        "the status bar's live background count stays on screen"
    );

    h.press(KeyCode::Esc);
    let after = h.render();
    assert!(
        after.contains("DRAFT-MARKER"),
        "the composer returns after Esc:\n{after}"
    );
    assert_eq!(h.app.input_rect.h, input_h);
    assert_eq!(h.app.transcript_height, transcript_before);
}

/// Clicking the page's `[X]` closes it, and clicking anywhere else in the page
/// dismisses nothing: the overlay owns the transcript, so a click cannot reach a
/// block it is covering.
#[tokio::test]
async fn notice_popup_closes_on_the_close_button_and_ignores_page_clicks() {
    let mut h = Harness::new(vec![MockReply::Text("reply".to_string())]).await;
    h.submit("hello").await;
    h.type_str("/cost");
    h.press(KeyCode::Enter);
    h.render();
    let close = h.app.modal_close.expect("the page publishes its [X]");
    click_at(&mut h.app, close.x + 1, close.y);
    assert!(h.app.popup.is_none(), "clicking [X] closes the page");

    // Reopen it and click in the body instead: the page stays up.
    h.type_str("/cost");
    h.press(KeyCode::Enter);
    h.render();
    let middle = h.app.transcript_height / 2;
    click_at(&mut h.app, 10, middle);
    assert!(
        h.app.popup.is_some(),
        "a click in the page dismisses nothing"
    );
    assert!(
        h.render().contains("tokens: ↑"),
        "the page is still drawn after the click"
    );
}

/// `/errors` lists the process diagnostics ring in the same notice page:
/// entries newest last, each with its level, target and message, and Esc closes
/// the page without touching the transcript.
#[tokio::test]
async fn errors_command_lists_the_ring_newest_last() {
    let mut h = Harness::new(vec![]).await;
    let log = hrdr_app::error_log::global();
    log.push(
        hrdr_app::error_log::Level::Warn,
        "notify::inotify",
        "INOTIFY-OLD-MARKER",
    );
    log.push(
        hrdr_app::error_log::Level::Error,
        "hrdr::turn",
        "TURN-NEW-MARKER",
    );
    let turn_marker = hrdr_app::error_log::global().latest_id();

    h.submit("/errors").await;
    // A startup toast can paint over the page's title row; clear it so the frame
    // under test is the page itself.
    h.app.toasts = hjkl_holler::HollerBus::new();
    let screen = h.render();
    assert!(screen.contains("diagnostics ("), "{screen}");
    let old = screen
        .find("INOTIFY-OLD-MARKER")
        .unwrap_or_else(|| panic!("the warning is listed:\n{screen}"));
    let new = screen
        .find("TURN-NEW-MARKER")
        .unwrap_or_else(|| panic!("the error is listed:\n{screen}"));
    assert!(old < new, "newest last:\n{screen}");
    assert!(screen.contains("WARN"), "{screen}");
    assert!(screen.contains("notify::inotify"), "{screen}");
    assert!(screen.contains("hrdr::turn"), "{screen}");

    h.press(KeyCode::Esc);
    assert!(h.app.popup.is_none(), "Esc closes the page");
    assert!(
        !h.render().contains("INOTIFY-OLD-MARKER"),
        "the page is gone"
    );
    assert!(
        h.app.errors_seen >= turn_marker,
        "opening the page acknowledges the ring it listed"
    );
}

/// A captured diagnostic never reaches the terminal: the loop's poll shows one
/// hint toast per batch of unseen records, and a stream of records inside the
/// cooldown neither re-toasts nor gets acknowledged early.
#[tokio::test]
async fn unseen_diagnostics_raise_one_hint_per_batch() {
    let mut h = Harness::new(vec![]).await;
    let log = hrdr_app::error_log::ErrorLog::new(8);
    h.app.errors_seen = 0;
    log.push(
        hrdr_app::error_log::Level::Warn,
        "notify::inotify",
        "HINT-ONE",
    );
    log.push(hrdr_app::error_log::Level::Error, "hrdr::turn", "HINT-TWO");

    h.app.poll_error_log_from(&log);
    assert_eq!(
        h.app.toasts.last_body(),
        Some("2 new diagnostics — /errors to view")
    );
    assert_eq!(h.app.errors_seen, 2, "the batch is acknowledged");

    h.app.toasts = hjkl_holler::HollerBus::new();
    h.app.poll_error_log_from(&log);
    assert_eq!(h.app.toasts.last_body(), None, "no repeat for seen records");

    // Inside the cooldown a fresh record is neither toasted nor acknowledged, so
    // the toast that does fire counts the whole batch.
    log.push(hrdr_app::error_log::Level::Warn, "hrdr::turn", "HINT-THREE");
    h.app.poll_error_log_from(&log);
    assert_eq!(
        h.app.toasts.last_body(),
        None,
        "the cooldown suppresses a second toast"
    );
    assert_eq!(h.app.errors_seen, 2, "the cooled-down batch stays unseen");

    // Once the cooldown has passed, the accumulated records raise one toast.
    h.app.errors_toast_at = Some(
        std::time::Instant::now()
            .checked_sub(crate::app::ERROR_TOAST_COOLDOWN * 2)
            .expect("the cooldown fits in an Instant"),
    );
    h.app.poll_error_log_from(&log);
    assert_eq!(
        h.app.toasts.last_body(),
        Some("1 new diagnostic — /errors to view")
    );
    assert_eq!(h.app.errors_seen, 3, "the batch is acknowledged after it");
}

/// Records captured before the app existed — the temp-dir fallback, a log file
/// that could not be opened — are the ones that explain a broken log directory,
/// so they must still toast: the cursor starts at zero and the first poll raises
/// the batch instead of pre-acknowledging it.
#[tokio::test]
async fn startup_records_are_unseen_until_the_first_poll() {
    let pushed = hrdr_app::error_log::global().push(
        hrdr_app::error_log::Level::Error,
        "hrdr::logging",
        "STARTUP-LOG-MARKER",
    );

    let mut h = Harness::new(vec![]).await;
    assert_eq!(
        h.app.errors_seen, 0,
        "a fresh app starts with nothing acknowledged"
    );

    h.app.poll_error_log();
    assert!(
        h.app.toasts.last_body().is_some(),
        "the startup record raises a hint on the first poll"
    );
    assert!(
        h.app.errors_seen >= pushed,
        "the poll acknowledged the batch ({} < {pushed})",
        h.app.errors_seen
    );
}

/// The loop's poll reads the process-wide ring; nothing passes it a local one.
#[tokio::test]
async fn the_unseen_hint_reads_the_global_ring() {
    let mut h = Harness::new(vec![]).await;
    let pushed = hrdr_app::error_log::global().push(
        hrdr_app::error_log::Level::Warn,
        "hrdr::test",
        "GLOBAL-RING-MARKER",
    );

    h.app.poll_error_log();

    assert!(
        h.app.toasts.last_body().is_some(),
        "the global ring's record raises a hint"
    );
    assert!(
        h.app.errors_seen >= pushed,
        "the poll acknowledged the global ring ({} < {pushed})",
        h.app.errors_seen
    );
}

/// The page's own `[X]` closes `/errors` too, through the shared modal frame —
/// and its alias `/log` opens the same page.
#[tokio::test]
async fn errors_popup_closes_on_its_close_button() {
    let mut h = Harness::new(vec![]).await;
    hrdr_app::error_log::global().push(
        hrdr_app::error_log::Level::Warn,
        "hrdr::logging",
        "CLOSE-BUTTON-MARKER",
    );
    h.submit("/log").await;
    h.render();
    assert!(
        h.app.popup.is_some(),
        "the alias opens the diagnostics page"
    );
    let close = h.app.modal_close.expect("the page publishes its [X]");
    click_at(&mut h.app, close.x + 1, close.y);
    assert!(h.app.popup.is_none(), "clicking [X] closes the page");
}
