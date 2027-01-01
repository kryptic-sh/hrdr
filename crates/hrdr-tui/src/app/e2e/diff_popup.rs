//! Middle-truncated `edit`/`replace` diffs and the full-diff popup.

use super::*;

use crate::app::HitRect;

/// An `edit` result: the summary line, the unified-diff header, then `lines`
/// added rows numbered so a test can name the top, middle and bottom of the
/// diff. `tag` keeps two diffs' rows apart.
fn edit_result(tag: &str, lines: usize) -> String {
    let mut out = format!(
        "edit applied: +{lines}/-0 lines across 1 file\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,0 +1,{lines} @@\n"
    );
    for i in 0..lines {
        out.push_str(&format!("+{tag} line {i}\n"));
    }
    out
}

/// One `edit`/`replace` tool entry's body, finished successfully.
fn edit_entry(id: &str, path: &str, result: String) -> Entry {
    Entry::now(EntryKind::Tool {
        id: id.into(),
        name: "edit".into(),
        args: format!(r#"{{"path":"{path}"}}"#),
        result,
        ok: true,
        done: true,
    })
}

/// The click rect the last frame published for the diff block at transcript
/// index `idx`, if it is on screen.
fn diff_hit(h: &Harness, idx: usize) -> Option<HitRect> {
    h.app
        .tool_hits
        .iter()
        .find(|(_, target)| matches!(*target, ui::ChunkTarget::Diff(i, _) if i == idx))
        .map(|(rect, _)| *rect)
}

/// A diff taller than the transcript viewport renders as its top and bottom
/// halves around a marker row naming what it hides — and becomes a click and
/// hover target that opens the full diff in a popup.
#[tokio::test]
async fn a_tall_diff_is_middle_truncated_and_opens_the_full_diff_on_click() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let result = edit_result("TALL", 200);
    let body_rows = result.lines().count() + 3; // header row, result rows, two pad rows
    h.app.push_entry(edit_entry("e1", "src/lib.rs", result));

    let screen = h.render();
    let viewport = h.app.transcript_height as usize;
    let expected_hidden = body_rows - (viewport - 1);
    assert!(
        expected_hidden > 0,
        "the diff is taller than the viewport ({body_rows} > {viewport})"
    );
    assert!(
        screen.contains(&format!("{expected_hidden} lines hidden")),
        "the marker names the rows it hides:\n{screen}"
    );
    assert!(
        screen.contains("TALL line 0"),
        "the top of the diff is shown:\n{screen}"
    );
    assert!(
        screen.contains("TALL line 199"),
        "the bottom of the diff is shown:\n{screen}"
    );
    assert!(
        !screen.contains("TALL line 100"),
        "the middle of the diff is hidden inline:\n{screen}"
    );

    let rect = diff_hit(&h, 0).unwrap_or_else(|| panic!("the diff is a click target:\n{screen}"));
    assert!(
        h.app.on_mouse(mouse_move(rect.x + 2, rect.y + 2)),
        "moving onto the truncated diff triggers a hover redraw"
    );
    assert_eq!(
        h.app.hovered_rect(),
        Some(rect),
        "the truncated diff is a hover target"
    );

    click_at(&mut h.app, rect.x + 2, rect.y + 2);
    assert_eq!(
        h.app.popup.as_ref().map(|p| &p.kind),
        Some(&crate::app::PopupKind::Diff),
        "clicking the truncated diff opens the full-diff popup"
    );
    let text = h.app.popup.as_ref().expect("popup open").text.clone();
    for line in ["TALL line 0", "TALL line 100", "TALL line 199"] {
        assert!(
            text.contains(line),
            "the popup holds the whole diff ({line} missing)"
        );
    }
    assert!(
        !text.contains("lines hidden"),
        "the popup is the untruncated diff"
    );

    let buf = h.frame();
    let screen = buffer_to_string(&buf);
    assert!(
        screen.contains("TALL line 0"),
        "the popup paints the diff's first page:\n{screen}"
    );
    let title = screen
        .lines()
        .nth(1)
        .unwrap_or_default()
        .trim_end()
        .to_string();
    assert!(
        title.starts_with("┃ edit src/lib.rs") && title.ends_with("[X]"),
        "the popup's title row names the call and carries the close button: {title:?}"
    );
    // The popup colors the diff like the transcript: the first added row is in
    // the success color.
    let row = screen
        .lines()
        .position(|l| l.contains("TALL line 0"))
        .expect("the first added row is on the popup's first page") as u16;
    let added = (0..buf.area.width)
        .filter_map(|x| buf.cell(Position::new(x, row)))
        .find(|c| c.symbol() == "+")
        .expect("the added row starts with its +");
    assert_eq!(
        added.fg, h.app.theme.success,
        "added rows wear the success color"
    );
}

/// A click target whose index still names a finished `edit` but whose entry
/// was replaced by another one opens nothing: the target carries the entry id
/// the frame that published it was drawn for.
#[tokio::test]
async fn a_diff_target_published_for_another_entry_opens_nothing() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app
        .push_entry(edit_entry("e1", "src/lib.rs", edit_result("FIRST", 20)));
    h.app
        .push_entry(edit_entry("e2", "src/other.rs", edit_result("SECOND", 20)));
    let first_id = h.app.transcript()[0].id();
    let second_id = h.app.transcript()[1].id();
    assert_ne!(first_id, second_id);

    h.app
        .click_tool_target(ui::ChunkTarget::Diff(0, second_id), 0);
    assert!(
        h.app.popup.is_none(),
        "the target's entry id no longer matches the entry at its index"
    );
    h.app
        .click_tool_target(ui::ChunkTarget::Diff(0, first_id), 0);
    assert_eq!(
        h.app.popup.as_ref().map(|p| &p.kind),
        Some(&crate::app::PopupKind::Diff),
        "the target published for the entry opens that entry's diff"
    );
    let text = &h.app.popup.as_ref().expect("popup open").text;
    assert!(
        text.contains("FIRST line 0") && !text.contains("SECOND line 0"),
        "the popup shows the entry the target was published for:\n{text}"
    );
}

/// A diff that already fits the transcript viewport renders in full: no
/// marker, no click target and no hover action.
#[tokio::test]
async fn a_short_diff_has_no_click_target_and_no_hover_action() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(edit_entry(
        "e1",
        "src/lib.rs",
        "@@ -1 +1 @@\n-SHORT-OLD\n+SHORT-NEW".to_string(),
    ));

    let screen = h.render();
    assert!(
        screen.contains("SHORT-NEW"),
        "the whole diff renders:\n{screen}"
    );
    assert!(
        !screen.contains("lines hidden"),
        "a diff that fits carries no truncation marker:\n{screen}"
    );
    assert!(
        diff_hit(&h, 0).is_none(),
        "a diff that fits publishes no click target"
    );
    let row = line_index_of(&screen, "SHORT-NEW").expect("the diff is on screen");
    let _ = h.app.on_mouse(mouse_move(2, row));
    assert_eq!(
        h.app.hovered_rect(),
        None,
        "a diff that fits is not a hover target"
    );
}

/// The full-diff popup scrolls through the diff, and closing it returns to the
/// transcript at the scroll position it was opened from.
#[tokio::test]
async fn the_full_diff_popup_scrolls_and_closing_returns_to_the_same_scroll() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("PROMPT-ABOVE-THE-DIFF"));
    h.app
        .push_entry(edit_entry("e1", "src/lib.rs", edit_result("LONG", 200)));
    // Scroll the transcript up off the newest output, so the position it must
    // return to is not simply "following".
    h.render();
    h.press(KeyCode::PageUp);
    h.render();
    let scroll = h.app.scroll_offset;
    assert!(scroll > 0, "the transcript is scrolled up");
    let before = h.render();

    let rect = diff_hit(&h, 1).expect("the truncated diff is on screen");
    click_at(&mut h.app, rect.x + 2, rect.y);
    assert!(
        matches!(
            h.app.popup.as_ref().map(|p| &p.kind),
            Some(crate::app::PopupKind::Diff)
        ),
        "the click opens the full-diff popup"
    );
    let screen = h.render();
    let (max, page) = {
        let p = h.app.popup.as_ref().expect("popup open");
        (p.max_scroll, p.page)
    };
    assert!(max > 0, "the diff is taller than the popup's page");
    assert!(screen.contains("LONG line 0"), "{screen}");

    h.press(KeyCode::Down);
    assert_eq!(
        h.app.popup.as_ref().expect("popup open").scroll,
        1,
        "Down scrolls the popup one row"
    );
    h.press(KeyCode::PageDown);
    assert_eq!(
        h.app.popup.as_ref().expect("popup open").scroll,
        (1 + page).min(max),
        "PgDn scrolls the popup one page, clamped to the last row"
    );
    let scrolled = h.render();
    assert!(
        !scrolled.contains("LONG line 0"),
        "the first page has scrolled away:\n{scrolled}"
    );

    // Page down past the end: the scroll stops at `max_scroll` instead of
    // running past the content.
    for _ in 0..max.div_ceil(page.max(1)) {
        h.press(KeyCode::PageDown);
        let scroll = h.app.popup.as_ref().expect("popup open").scroll;
        assert!(
            scroll <= max,
            "PgDn never scrolls past max_scroll ({scroll} > {max})"
        );
    }
    assert_eq!(
        h.app.popup.as_ref().expect("popup open").scroll,
        max,
        "paging past the end pins the scroll at the last row"
    );

    h.press(KeyCode::Esc);
    assert!(h.app.popup.is_none(), "Esc closes the popup");
    assert_eq!(
        h.app.scroll_offset, scroll,
        "the transcript's scroll position is unchanged"
    );
    assert_eq!(
        h.render(),
        before,
        "closing returns to the transcript at the same scroll"
    );
}

/// Resizing the terminal recomputes the truncation: a taller viewport lets a
/// diff that only just overflowed render in full (no marker, no click target),
/// and shrinking the terminal truncates it again.
#[tokio::test]
async fn resizing_the_terminal_recomputes_the_diff_truncation() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let result = edit_result("RESIZE", 60);
    let body_rows = result.lines().count() + 3;
    h.app.push_entry(edit_entry("e1", "src/lib.rs", result));

    // Short terminal: the block overflows and is truncated.
    let screen = h.render_h(28);
    let viewport = h.app.transcript_height as usize;
    assert!(
        body_rows > viewport,
        "the diff overflows the short viewport ({body_rows} > {viewport})"
    );
    assert!(screen.contains("lines hidden"), "{screen}");
    assert!(diff_hit(&h, 0).is_some(), "the truncated diff is clickable");

    // Tall terminal: the whole block fits, so it renders in full.
    let screen = h.render_h(120);
    let viewport = h.app.transcript_height as usize;
    assert!(
        body_rows <= viewport,
        "the diff fits the tall viewport ({body_rows} <= {viewport})"
    );
    assert!(
        !screen.contains("lines hidden"),
        "a viewport the diff fits drops the marker:\n{screen}"
    );
    assert!(
        screen.contains("RESIZE line 30"),
        "the middle is shown:\n{screen}"
    );
    assert!(
        diff_hit(&h, 0).is_none(),
        "a diff that fits after the resize publishes no click target"
    );

    // Shrinking again truncates it once more.
    let screen = h.render_h(28);
    assert!(screen.contains("lines hidden"), "{screen}");
    assert!(
        diff_hit(&h, 0).is_some(),
        "the diff is clickable again after shrinking"
    );
}
