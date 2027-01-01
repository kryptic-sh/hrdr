//! Keyboard input: Ctrl+C, the stash, history, pastes and vim mode.

use super::*;

/// Ctrl+C reads most-local-first: a non-empty box is a draft put aside on the
/// stash (the same stack `Ctrl+S` hands back); an empty one with something in
/// flight is an interrupt; an empty one with nothing running arms, then
/// confirms, the quit.
#[tokio::test]
async fn ctrl_c_stashes_the_draft_then_interrupts_then_quits() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("half-typed");

    h.ctrl('c');
    assert_eq!(h.app.editor.content().trim(), "", "the box is cleared");
    assert_eq!(h.app.stash.len(), 1, "the draft went onto the stash");
    assert!(h.app.running(), "stashing a draft leaves the turn alone");
    assert!(!h.app.quit_armed, "and doesn't arm the quit");

    // The box says where it went, and Ctrl+S hands it straight back.
    let screen = h.render();
    assert!(screen.contains("1 draft stashed"), "it says so:\n{screen}");
    h.ctrl('s');
    assert_eq!(
        h.app.editor.content().trim(),
        "half-typed",
        "the interrupted draft comes back"
    );
    assert!(h.app.stash.is_empty());

    h.app.editor.set_content("");
    h.ctrl('c');
    assert!(!h.app.running(), "an empty box makes Ctrl+C an interrupt");
    assert!(
        !h.app.quit_armed,
        "interrupting doesn't arm the quit either"
    );

    h.ctrl('c');
    assert!(h.app.quit_armed, "idle and empty: the first press arms");
    assert!(!h.app.should_quit);
    h.ctrl('c');
    assert!(h.app.should_quit, "the second consecutive press quits");
}

/// Ctrl+S is a draft stack: it puts a non-empty box aside and hands the newest
/// one back when the box is empty, so several drafts can wait at once.
#[tokio::test]
async fn ctrl_s_stashes_and_pops_drafts() {
    let mut h = Harness::new(vec![]).await;

    h.type_str("first thought");
    h.ctrl('s');
    assert_eq!(h.app.editor.content().trim(), "", "the box is cleared");

    h.type_str("second thought");
    h.ctrl('s');
    assert_eq!(h.app.stash.len(), 2, "the stash stacks up");

    // Empty box: newest first.
    h.ctrl('s');
    assert_eq!(h.app.editor.content().trim(), "second thought");
    // ...and a non-empty box stashes again rather than popping.
    h.ctrl('s');
    assert_eq!(h.app.editor.content().trim(), "");
    h.ctrl('s');
    assert_eq!(h.app.editor.content().trim(), "second thought");

    h.app.editor.set_content("");
    h.ctrl('s');
    assert_eq!(h.app.editor.content().trim(), "first thought");

    // Nothing left to pop: the empty box stays empty.
    h.app.editor.set_content("");
    h.ctrl('s');
    assert_eq!(h.app.editor.content().trim(), "");
    assert!(h.app.stash.is_empty());
}

/// Ctrl+S stashes the whole composer, not only its words: a draft put aside with
/// an image on it comes back with that image, and the draft stashed on top of it
/// comes back with nothing.
///
/// The text and the pending attachments were two pieces of composer state and
/// only one of them was stashed, so popping a *different* draft handed it an
/// image that was never typed with it.
#[tokio::test]
async fn the_stash_carries_each_drafts_own_attachments() {
    let mut h = Harness::new(vec![]).await;
    let m = mock_clipboard(hjkl_clipboard::Capabilities::all());
    m.preset_available(
        hjkl_clipboard::Selection::Clipboard,
        Ok(vec![hjkl_clipboard::MimeType::Png]),
    );
    m.preset_get(
        hjkl_clipboard::Selection::Clipboard,
        hjkl_clipboard::MimeType::Png,
        Ok(png_bytes(64)),
    );
    h.app.clipboard = Some(hjkl_clipboard::Clipboard::with_backend(Box::new(m)));

    // A draft with a picture on it, put aside…
    h.type_str("what is in this");
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1, "the composer holds it");
    h.ctrl('s');
    assert!(
        h.app.pending_attachments.is_empty(),
        "the image went into the stash with the draft it belongs to"
    );

    // …then a plain one on top of it.
    h.type_str("no picture here");
    h.ctrl('s');
    assert_eq!(h.app.stash.len(), 2, "the stash stacks up");

    // Newest first: the plain draft comes back plain.
    h.ctrl('s');
    assert_eq!(h.app.editor.content().trim(), "no picture here");
    assert!(
        h.app.pending_attachments.is_empty(),
        "no image leaked out of the draft underneath it"
    );

    // And the one under it comes back with the image it was typed with.
    h.app.editor.set_content("");
    h.ctrl('s');
    assert_eq!(h.app.editor.content().trim(), "what is in this");
    assert_eq!(h.app.pending_attachments.len(), 1, "its own image is back");
    assert_eq!(h.app.pending_attachments[0].filename(), "pasted-1.png");

    // A box holding only an image is a draft too, so Ctrl+S stashes it rather
    // than reading the empty text as "pop" — which would have to either merge the
    // image into whichever draft came back or drop it.
    h.app.editor.set_content("");
    assert_eq!(h.app.pending_attachments.len(), 1, "still on the composer");
    h.ctrl('s');
    assert!(
        h.app.pending_attachments.is_empty(),
        "an image with no text is stashed, not popped over"
    );
    assert_eq!(h.app.stash.len(), 1);
    h.ctrl('s');
    assert_eq!(h.app.editor.content().trim(), "");
    assert_eq!(h.app.pending_attachments.len(), 1, "and it comes back");
}

/// The input pane's top padding line is a status line for the box: blank while
/// there is nothing to report, "N drafts stashed" while Ctrl+S drafts wait, and
/// "history N/M" while Up/Down browse the recall list (N counting from the
/// newest). Both can show at once.
#[tokio::test]
async fn input_indicator_reports_stash_and_history() {
    let mut h = Harness::new(vec![]).await;

    // Nothing to report: the padding line stays blank (its only content is the
    // pane's left bar).
    let screen = h.render();
    let pad_row = h.app.input_rect.y as usize;
    assert!(
        screen
            .lines()
            .nth(pad_row)
            .unwrap()
            .trim_start_matches(crate::ui::BORDER_BAR)
            .trim()
            .is_empty(),
        "the padding line is blank with nothing to report"
    );

    h.type_str("first thought");
    h.ctrl('s');
    let screen = h.render();
    assert!(screen.contains("1 draft stashed"), "one stash: {screen:?}");

    h.type_str("second thought");
    h.ctrl('s');
    let screen = h.render();
    assert!(
        screen.contains("2 drafts stashed"),
        "two stashes: {screen:?}"
    );

    // Browsing history reports position/total, counting from the newest. The
    // TOTAL is whatever the shared sandbox history file holds (other parallel
    // tests record into it), so assert the selected count, which is
    // deterministic: first Up is always 1, second Up 2.
    h.app.history.record("entry-a");
    h.app.history.record("entry-b");
    h.app.editor.set_content("a draft");
    h.press(KeyCode::Up);
    let screen = h.render();
    assert!(
        screen.contains("history 1/"),
        "first Up lands on the newest: {screen:?}"
    );
    h.press(KeyCode::Up);
    let screen = h.render();
    assert!(
        screen.contains("history 2/"),
        "second Up steps one further back: {screen:?}"
    );

    // Down past the newest restores the draft and leaves browsing.
    h.press(KeyCode::Down);
    h.press(KeyCode::Down);
    let screen = h.render();
    assert!(
        !screen.contains("history 1/") && !screen.contains("history 2/"),
        "browsing ended: {screen:?}"
    );
    assert!(
        screen.contains("2 drafts stashed"),
        "the stash indicator stays: {screen:?}"
    );

    // Popping the stash clears the indicator again.
    h.app.editor.set_content("");
    h.ctrl('s'); // pops "second thought"
    h.app.editor.set_content("");
    h.ctrl('s'); // pops "first thought"
    assert!(h.app.stash.is_empty());
    let screen = h.render();
    assert!(
        !screen.contains("draft stashed"),
        "indicator cleared with the stash: {screen:?}"
    );
}

/// The session name is drawn right-aligned on the input pane's top padding row,
/// inside the content band: its right edge sits `BLOCK_PAD_X` columns off the
/// row's right edge. Both layout styles keep that row, and an unnamed session
/// leaves the right side empty.
#[tokio::test]
async fn the_input_pad_row_shows_the_session_name_on_the_right() {
    let mut h = Harness::new(vec![]).await;
    for style in [
        crate::app::LayoutStyle::Comfy,
        crate::app::LayoutStyle::Compact,
    ] {
        h.app.layout = style;
        h.app.state_mut().name = "release checks".into();
        let screen = h.render();
        let row = screen
            .lines()
            .nth(h.app.input_rect.y as usize)
            .expect("the input pane's pad row is on screen")
            .to_string();
        assert_eq!(
            trailing_blanks(&row),
            ui::BLOCK_PAD_X,
            "{style:?}: the name ends at the content band's right edge: {row:?}"
        );
        assert!(
            row.trim_end().ends_with("release checks"),
            "{style:?}: the name sits at the right end of the pad row: {row:?}"
        );
    }

    h.app.state_mut().name = String::new();
    let screen = h.render();
    let row = screen
        .lines()
        .nth(h.app.input_rect.y as usize)
        .expect("the input pane's pad row is on screen");
    assert!(
        without_bar(row).is_empty(),
        "an unnamed session draws nothing on the right: {row:?}"
    );
}

/// The left status bits and the right session name share the one padding row:
/// the bits keep the columns they ask for and the name stays right-aligned
/// after them, with at least one blank column between the two.
#[tokio::test]
async fn the_pad_row_shares_its_row_between_the_bits_and_the_name() {
    let mut h = Harness::new(vec![]).await;
    h.app.state_mut().name = "release checks".into();
    h.type_str("first thought");
    h.ctrl('s');
    h.type_str("second thought");
    h.ctrl('s');

    let screen = h.render();
    let row = screen
        .lines()
        .nth(h.app.input_rect.y as usize)
        .expect("the input pane's pad row is on screen")
        .to_string();
    let bits = "2 drafts stashed";
    assert!(row.contains(bits), "both stashes are reported: {row:?}");
    assert!(
        row.trim_end().ends_with("release checks"),
        "and the name still ends at the right edge: {row:?}"
    );
    let chars: Vec<char> = row.chars().collect();
    let bits_at = chars
        .windows(bits.chars().count())
        .position(|w| w.iter().collect::<String>() == bits)
        .expect("the bits are drawn");
    let name_at = chars.len() - ui::BLOCK_PAD_X - "release checks".len();
    assert!(
        name_at > bits_at + bits.len(),
        "a blank column separates the bits from the name: {row:?}"
    );
}

/// A narrow pane keeps the left bits whole and shortens the name with `…` to
/// the columns they leave, still right-aligned in the content band.
#[tokio::test]
async fn a_narrow_pad_row_truncates_the_name_not_the_bits() {
    let mut h = Harness::new(vec![]).await;
    h.app.state_mut().name = "a-very-long-session-name".into();
    h.type_str("first thought");
    h.ctrl('s');
    h.type_str("second thought");
    h.ctrl('s');

    // 30 columns: content band 26, the bits' 16 plus one blank column leave the
    // name 9.
    let screen = h.render_w(30);
    let row = screen
        .lines()
        .nth(h.app.input_rect.y as usize)
        .expect("the input pane's pad row is on screen")
        .to_string();
    assert_eq!(row.chars().count(), 30, "the whole row: {row:?}");
    assert!(
        row.contains("2 drafts stashed"),
        "the bits stay whole: {row:?}"
    );
    assert!(
        row.contains("a-very-l…"),
        "the name is cut to what is left: {row:?}"
    );
    assert!(
        !row.contains("a-very-long-session-name"),
        "the full name does not fit: {row:?}"
    );
    assert_eq!(
        trailing_blanks(&row),
        ui::BLOCK_PAD_X,
        "the shortened name is still right-aligned: {row:?}"
    );
}

/// Columns of blank cells after a painted row's last non-blank cell.
fn trailing_blanks(row: &str) -> usize {
    row.chars().rev().take_while(|c| *c == ' ').count()
}

/// A recalled multi-line entry does not trap the arrows: Up/Down keep walking
/// history while a multi-line item is loaded, instead of moving the cursor a
/// line inside it (the old `!contains('\n')` gate stranded the user on the
/// item).
#[tokio::test]
async fn arrows_walk_history_across_multi_line_entries() {
    let mut h = Harness::new(vec![]).await;
    h.app.history.record("entry-a");
    h.app.history.record("multi\nline");

    h.press(KeyCode::Up); // empty box → newest: the multi-line entry
    assert_eq!(h.app.editor.content(), "multi\nline");
    h.press(KeyCode::Up); // ← previously got stuck moving the cursor instead
    assert_eq!(h.app.editor.content(), "entry-a");
    h.press(KeyCode::Down);
    assert_eq!(h.app.editor.content(), "multi\nline");
    h.press(KeyCode::Down); // past the newest → the stashed (empty) draft
    assert_eq!(h.app.editor.content(), "");
}

/// Editing a recalled multi-line entry before stepping on keeps the edit: Down
/// past the newest returns the edited text, not the pre-browsing draft.
#[tokio::test]
async fn editing_a_recalled_multi_line_entry_returns_the_edit() {
    let mut h = Harness::new(vec![]).await;
    h.app.history.record("entry-a");
    h.app.history.record("multi\nline");

    h.press(KeyCode::Up); // → "multi\nline"
    assert_eq!(h.app.editor.content(), "multi\nline");
    h.press(KeyCode::Up); // → "entry-a"
    h.type_str(" + edited");
    h.press(KeyCode::Down); // back to "multi\nline"
    assert_eq!(h.app.editor.content(), "multi\nline");
    h.press(KeyCode::Down); // past the newest → the edited text comes back
    assert_eq!(h.app.editor.content(), "entry-a + edited");
}

/// A poisoned clipboard — a multi-MB blob, which a web page can put there — is
/// capped at `MAX_PASTE_CHARS`: the editor buffer must not grow to a
/// multi-MB-per-frame re-wrap cost, and the login key field must not accept an
/// oversized paste that later lands in the auth file. The truncation is
/// warned, not silent.
#[tokio::test]
async fn an_oversized_paste_is_capped_and_warned() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let huge = "x".repeat(super::super::MAX_PASTE_CHARS + 10_000);
    h.app.on_paste(&huge);

    let buf = h.app.editor.content();
    assert_eq!(
        buf.chars().count(),
        super::super::MAX_PASTE_CHARS,
        "the buffer holds exactly the cap, not the full blob"
    );
    assert!(
        h.app
            .toasts
            .last_body()
            .is_some_and(|b| b.contains("paste too large")),
        "a truncation warning toast is showing"
    );
}

/// The login key field gets the same cap as the composer — an oversized paste
/// must not land in the auth file through a second, uncapped door.
#[tokio::test]
async fn an_oversized_login_paste_is_capped_too() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.login_modal = Some(super::super::LoginModal::Key {
        name: "openai".to_string(),
        label: "OpenAI".to_string(),
        warning: String::new(),
        input: String::new(),
    });
    let huge = "k".repeat(super::super::MAX_PASTE_CHARS + 10_000);
    h.app.on_paste(&huge);
    let LoginModal::Key { input, .. } = h.app.login_modal.as_ref().expect("modal open") else {
        panic!("login modal open");
    };
    assert!(
        input.chars().count() <= super::super::MAX_PASTE_CHARS,
        "the login field is capped too: {} chars",
        input.chars().count()
    );
}

/// A paste belongs to the modal that owns the page: while a notice popup or a
/// selector is open, pasted text must not reach the composer under it (the
/// login key field keeps the paste; see the cap test above).
#[tokio::test]
async fn a_paste_does_not_reach_the_composer_while_a_modal_owns_the_page() {
    let mut h = Harness::new(vec![]).await;

    h.type_str("/help");
    h.press(KeyCode::Enter);
    assert!(h.app.popup.is_some(), "the help page is open");
    h.app.on_paste("PASTED-INTO-POPUP");
    assert_eq!(
        h.app.editor.content(),
        "",
        "a paste under a notice popup does not reach the composer"
    );
    assert!(h.app.popup.is_some(), "the paste leaves the page open");
    h.press(KeyCode::Esc);

    h.type_str("/theme");
    h.press(KeyCode::Enter);
    assert!(h.app.theme_selector.is_some(), "the theme picker is open");
    h.app.on_paste("PASTED-INTO-SELECTOR");
    assert_eq!(
        h.app.editor.content(),
        "",
        "a paste under a selector does not reach the composer"
    );
    let sel = h.app.theme_selector.as_ref().expect("theme picker open");
    assert_eq!(
        sel.filter, "",
        "the paste does not type into the picker's search either"
    );
}

/// In vim, Esc and Enter go to a half-finished editor state before the app:
/// during a turn Esc leaves Visual instead of arming the cancel, and Enter
/// finishes a `/search` instead of sending the draft.
#[tokio::test]
async fn vim_esc_and_enter_finish_the_editor_state_first() {
    let mut h = Harness::new(vec![]).await;
    h.app.editor = Box::new(hrdr_editor::VimEngine::with_clipboard(test_clipboard()));
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    for c in "ifoo bar".chars() {
        h.app.on_key(key(c));
    }
    h.press(KeyCode::Esc);
    assert!(
        !h.app.cancel_armed,
        "leaving Insert does not arm the cancel"
    );

    h.app.on_key(key('v'));
    h.press(KeyCode::Esc);
    assert!(!h.app.cancel_armed, "leaving Visual does not arm it either");
    assert_eq!(h.app.editor.mode_label(), "NORMAL");

    for c in "0/ba".chars() {
        h.app.on_key(key(c));
    }
    h.press(KeyCode::Enter);
    assert_eq!(h.app.steering_len_for_test(), 0, "Enter ended the search");
    assert_eq!(h.app.editor.content().trim_end(), "foo bar");

    h.press(KeyCode::Esc);
    assert!(
        h.app.cancel_armed,
        "an idle Normal-mode Esc arms the cancel"
    );
    h.press(KeyCode::Enter);
    assert_eq!(h.app.steering_len_for_test(), 1, "an idle Enter sends");
}

/// Ctrl+D after a pending `d` is the operator's motion, not a transcript
/// scroll; once the operator is dropped, Ctrl+D scrolls again.
#[tokio::test]
async fn vim_ctrl_d_after_an_operator_does_not_scroll() {
    let mut h = Harness::new(vec![]).await;
    h.app.editor = Box::new(hrdr_editor::VimEngine::with_clipboard(test_clipboard()));
    h.app.transcript_height = 20;
    h.app.scroll_offset = 10;
    let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
    h.app
        .on_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
    h.app.on_key(ctrl_d);
    assert_eq!(h.app.scroll_offset, 10, "Ctrl+D went to the operator");
    h.press(KeyCode::Esc);
    h.app.on_key(ctrl_d);
    assert!(h.app.scroll_offset < 10, "an idle Ctrl+D scrolls");
}

/// A plain engine whose every key runs into a clipboard failure — a stand-in
/// for a vim yank on a machine without a clipboard, which a test cannot cause.
struct FailingClipboardEngine(hrdr_editor::PlainEngine);

impl hrdr_editor::EditorEngine for FailingClipboardEngine {
    fn feed_key(&mut self, key: hrdr_editor::EditorKey) {
        self.0.feed_key(key);
    }
    fn content(&self) -> String {
        self.0.content()
    }
    fn set_content(&mut self, text: &str) {
        self.0.set_content(text);
    }
    fn mode_label(&self) -> &'static str {
        self.0.mode_label()
    }
    fn chars_after_cursor(&self) -> usize {
        self.0.chars_after_cursor()
    }
    fn is_insert(&self) -> bool {
        self.0.is_insert()
    }
    fn wants_submit(&self, key: &hrdr_editor::EditorKey) -> bool {
        self.0.wants_submit(key)
    }
    fn keybind_hint(&self) -> &'static str {
        self.0.keybind_hint()
    }
    fn take_notice(&mut self) -> Option<&'static str> {
        Some("clipboard unavailable")
    }
}

impl hrdr_editor::TuiRender for FailingClipboardEngine {
    fn render(&mut self, frame: &mut ratatui::Frame, area: ratatui::layout::Rect) {
        self.0.render(frame, area);
    }
}

/// What a key ran into in the editor reaches the user as a toast.
#[tokio::test]
async fn an_editor_notice_after_a_key_becomes_a_toast() {
    let mut h = Harness::new(vec![]).await;
    h.app.editor = Box::new(FailingClipboardEngine(hrdr_editor::PlainEngine::new()));
    h.app
        .on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    assert_eq!(h.app.toasts.last_body(), Some("clipboard unavailable"));
}

/// Vim undo reaches across a history recall: the recalled text replaced the
/// draft as one undoable edit, so `u` brings the draft back instead of finding
/// an emptied undo history.
#[tokio::test]
async fn vim_undo_brings_back_the_draft_a_recall_replaced() {
    let mut h = Harness::new(vec![]).await;
    h.app.editor = Box::new(hrdr_editor::VimEngine::with_clipboard(test_clipboard()));
    h.app.record_history("sent earlier");
    let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    for c in "idraft".chars() {
        h.app.on_key(key(c));
    }
    h.app
        .on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    h.app.on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(h.app.editor.content().trim_end(), "sent earlier");
    h.app.on_key(key('u'));
    assert_eq!(h.app.editor.content().trim_end(), "draft");
}

/// What is taken out of the vim editor and put back is the same text, and typing
/// goes on after it.
#[tokio::test]
async fn a_draft_comes_back_to_vim_as_it_was() {
    let mut h = Harness::new(vec![]).await;
    h.vim_insert();
    h.type_str("two");
    h.press(KeyCode::Enter);
    h.type_str("lines");
    for _ in 0..2 {
        h.ctrl('s');
        assert_eq!(h.app.editor.content(), "", "stashed");
        h.ctrl('s');
        assert_eq!(h.app.editor.content(), "two\nlines", "popped");
    }
    h.type_str("!");
    assert_eq!(h.app.editor.content(), "two\nlines!");
}

/// History compares the box with the entry it put there, to keep an edited one as
/// the draft. In vim every entry looked edited, and took the draft's place.
#[tokio::test]
async fn browsing_history_in_vim_keeps_the_draft() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.vim_insert();
    h.app.record_history("first");
    h.app.record_history("second");
    h.type_str("my draft");
    for key in [KeyCode::Up, KeyCode::Up, KeyCode::Down, KeyCode::Down] {
        h.press(key);
    }
    assert_eq!(h.app.editor.content(), "my draft");
}

/// Ctrl+D scrolls and never quits, whatever the box holds.
///
/// It used to end the session on an empty input, shell-style, from an arm that
/// sat above the Normal-mode scroll so it won in every mode. That is gone: a key
/// that scrolls or quits depending on whether the box happens to be empty ends
/// sessions by accident, and its pair Ctrl+U never quit anything. Quitting is
/// Ctrl+Q, Ctrl+C twice, or `/exit`.
///
/// Empty *and* non-empty are both asserted, because the old behaviour differed
/// between them — a test that only tried one would still pass with the quit arm
/// back in place.
#[tokio::test]
async fn ctrl_d_scrolls_and_never_quits() {
    let mut h = Harness::new(vec![]).await;
    h.app.editor = Box::new(hrdr_editor::VimEngine::with_clipboard(test_clipboard()));
    assert_eq!(
        h.app.editor.mode_label(),
        "NORMAL",
        "vim starts in Normal mode"
    );
    h.app.transcript_height = 20;

    // A non-empty draft scrolls down — the offset is measured from the bottom,
    // so scrolling down *decreases* it. Start scrolled up to see the move.
    h.app.editor.set_content("a draft in progress");
    h.app.scroll_offset = 10;
    h.app
        .on_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    assert!(!h.app.should_quit, "a non-empty draft must not quit");
    assert!(h.app.scroll_offset < 10, "Normal-mode Ctrl+D scrolls");

    // The case that used to quit: an empty box scrolls exactly the same way.
    h.app.editor.set_content("");
    h.app.scroll_offset = 10;
    h.app
        .on_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    assert!(!h.app.should_quit, "an empty box must not quit either");
    assert!(
        h.app.scroll_offset < 10,
        "an empty box scrolls rather than quitting"
    );

    // And a box holding only a pasted image — the state that made the old
    // text-only emptiness test disagree with every other key — is no different,
    // because nothing about Ctrl+D asks what the composer holds any more.
    let m = mock_clipboard(hjkl_clipboard::Capabilities::all());
    m.preset_available(
        hjkl_clipboard::Selection::Clipboard,
        Ok(vec![hjkl_clipboard::MimeType::Png]),
    );
    m.preset_get(
        hjkl_clipboard::Selection::Clipboard,
        hjkl_clipboard::MimeType::Png,
        Ok(png_bytes(64)),
    );
    h.app.clipboard = Some(hjkl_clipboard::Clipboard::with_backend(Box::new(m)));
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1, "the paste landed");
    h.app.scroll_offset = 10;
    h.app
        .on_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    assert!(!h.app.should_quit, "a pending image must not quit either");
    assert_eq!(
        h.app.pending_attachments.len(),
        1,
        "and the image is still on the composer"
    );
}
