//! Transcript rendering: blocks, backgrounds, reasoning, separators and caching.

use super::*;

#[tokio::test]
async fn reasoning_hidden_shows_a_summary_until_thinking() {
    // Reasoning is hidden by default: the thought is stored as
    // EntryKind::Reasoning but renders as a folded summary line — never the raw
    // text — until /thinking on shows it.
    let mut h = Harness::new(vec![MockReply::TextWithReasoning {
        reasoning: "secret thought".to_string(),
        text: "visible reply".to_string(),
    }])
    .await;
    assert!(!h.app.thinking, "thinking must default to false");
    assert!(!h.app.verbose, "verbose must default to false");
    h.submit("think aloud").await;
    assert!(!h.app.running());
    let screen = h.render();
    assert!(
        !screen.contains("secret thought"),
        "reasoning leaked into render when disabled:\n{screen}"
    );
    assert!(
        screen.contains("Thought for"),
        "the hidden thought leaves a summary entry:\n{screen}"
    );
    assert!(
        screen.contains("visible reply"),
        "text reply missing from render:\n{screen}"
    );
    // /thinking on shows the thinking in full without turning verbose on.
    h.submit("/thinking on").await;
    assert!(h.app.thinking, "/thinking on shows reasoning");
    assert!(!h.app.verbose, "/thinking on leaves verbose off");
    let screen = h.render();
    assert!(
        screen.contains("secret thought"),
        "/thinking on must render the thinking:\n{screen}"
    );
    // /thinking off folds it back behind the summary.
    h.submit("/thinking off").await;
    assert!(!h.app.thinking, "/thinking off hides reasoning");
    assert!(
        !h.render().contains("secret thought"),
        "reasoning leaked after /thinking off"
    );
}

/// `/verbose` is a strict on/off toggle — the rename of `/expand`. A bare
/// `/verbose` flips the mode, `on`/`off` set it. On fans every tool GROUP out
/// in full; off folds them all back behind their summaries.
#[tokio::test]
async fn verbose_toggles_all_tool_blocks_between_on_and_off() {
    let mut h = Harness::new(vec![]).await;
    let t = |secs: i64| hrdr_app::time_from_unix(secs, jiff::Timestamp::now());
    // Two finished calls: a group of two, folded behind its summary by default.
    // The result text appears in no collapsed form, so its presence is proof
    // the calls rendered in full.
    h.app.transcript_mut().push(Entry::at(
        EntryKind::Tool {
            id: "c1".into(),
            name: "shell".into(),
            args: r#"{"command":"echo hi"}"#.into(),
            result: "VERBOSE-MODE-RESULT".into(),
            ok: true,
            done: true,
        },
        t(1_700_000_000),
    ));
    h.app.transcript_mut().push(Entry::at(
        EntryKind::Tool {
            id: "c2".into(),
            name: "read".into(),
            args: r#"{"path":"x"}"#.into(),
            result: "SECOND-RESULT".into(),
            ok: true,
            done: true,
        },
        t(1_700_000_001),
    ));
    assert!(!h.app.verbose, "default is folded behind the summary");
    assert!(
        !h.render().contains("VERBOSE-MODE-RESULT"),
        "folded by default"
    );

    // Bare `/verbose` toggles on: the collapsed block renders in full.
    h.submit("/verbose").await;
    assert!(h.app.verbose, "a bare /verbose turns the mode on");
    assert!(
        h.render().contains("VERBOSE-MODE-RESULT"),
        "on shows every tool's full output"
    );

    // `/verbose off` collapses everything and returns to manual mode.
    h.submit("/verbose off").await;
    assert!(!h.app.verbose, "/verbose off turns the mode off");
    assert!(
        !h.render().contains("VERBOSE-MODE-RESULT"),
        "off collapses again"
    );

    // The explicit setter, then the flip back off.
    h.submit("/verbose on").await;
    assert!(h.app.verbose, "/verbose on sets the mode on");
    h.submit("/verbose").await;
    assert!(!h.app.verbose, "a bare /verbose flips back off");
    assert!(!h.app.thinking, "/verbose does not touch thinking");
}

#[tokio::test]
async fn thinking_and_verbose_toggles_are_independent() {
    let mut h = Harness::new(vec![]).await;
    let t = |secs: i64| hrdr_app::time_from_unix(secs, jiff::Timestamp::now());
    h.app.transcript_mut().push(Entry::at(
        EntryKind::Reasoning {
            text: "THINKING-ONLY-THOUGHT".into(),
            took_ms: Some(1_200),
        },
        t(1_700_000_000),
    ));
    let reasoning_id = h.app.transcript().last().unwrap().id();
    h.app.transcript_mut().push(Entry::at(
        EntryKind::Tool {
            id: "c1".into(),
            name: "shell".into(),
            args: r#"{"command":"echo hi"}"#.into(),
            result: "VERBOSE-ONLY-OUTPUT".into(),
            ok: true,
            done: true,
        },
        t(1_700_000_001),
    ));

    // Default: both folded.
    let screen = h.render();
    assert!(
        !screen.contains("THINKING-ONLY-THOUGHT"),
        "reasoning starts folded:\n{screen}"
    );
    assert!(
        !screen.contains("VERBOSE-ONLY-OUTPUT"),
        "tool output starts folded:\n{screen}"
    );

    // `/thinking` (bare toggle) turns thinking on and repaints immediately
    // while keeping tool output compact.
    h.submit("/thinking").await;
    assert!(h.app.thinking);
    assert!(!h.app.verbose);
    let screen = h.render();
    assert!(
        screen.contains("THINKING-ONLY-THOUGHT"),
        "thinking=true renders reasoning in full:\n{screen}"
    );
    assert!(
        !screen.contains("VERBOSE-ONLY-OUTPUT"),
        "thinking=true must not expand tool output:\n{screen}"
    );

    // Bare `/thinking` toggles back off and repaints immediately.
    h.submit("/thinking").await;
    assert!(!h.app.thinking);
    let screen = h.render();
    assert!(
        !screen.contains("THINKING-ONLY-THOUGHT"),
        "toggling /thinking off repaints reasoning collapsed:\n{screen}"
    );

    // `/verbose on` expands tool output while keeping reasoning collapsed.
    h.submit("/verbose on").await;
    assert!(h.app.verbose);
    assert!(!h.app.thinking);
    let screen = h.render();
    assert!(
        screen.contains("VERBOSE-ONLY-OUTPUT"),
        "verbose=true expands tool output:\n{screen}"
    );
    assert!(
        !screen.contains("THINKING-ONLY-THOUGHT"),
        "verbose=true must not expand reasoning:\n{screen}"
    );

    // Individually opening a reasoning block still works while verbose=true,
    // and `/verbose off` folds the section without clearing that open state:
    // listing the section again shows the thought's body still open.
    h.app.open_entries.insert(reasoning_id);
    let screen = h.render();
    assert!(
        screen.contains("THINKING-ONLY-THOUGHT") && screen.contains("VERBOSE-ONLY-OUTPUT"),
        "individually opened reasoning renders alongside expanded tool:\n{screen}"
    );
    h.submit("/verbose off").await;
    let screen = h.render();
    assert!(
        !screen.contains("VERBOSE-ONLY-OUTPUT") && !screen.contains("THINKING-ONLY-THOUGHT"),
        "/verbose off folds the section back behind its summary:\n{screen}"
    );
    assert!(
        h.app.open_entries.contains(&reasoning_id),
        "/verbose off does not clear the individually opened reasoning"
    );
    let reasoning_idx = h
        .app
        .transcript()
        .iter()
        .position(|entry| entry.id() == reasoning_id)
        .expect("the reasoning entry is in the transcript");
    let head = hrdr_transcript::activity_section_head(h.app.transcript(), reasoning_idx)
        .map(|index| h.app.transcript()[index].id())
        .expect("the thought and call share one section");
    h.app.active_tool_groups_mut().insert(head);
    h.app.invalidate_transcript_view();
    let screen = h.render();
    assert!(
        screen
            .lines()
            .any(|line| line.trim_start().starts_with("THINKING-ONLY-THOUGHT")),
        "listing the section shows the opened thought's body:\n{screen}"
    );

    // `/thinking off` clears individually opened reasoning blocks too.
    h.submit("/thinking off").await;
    let screen = h.render();
    assert!(
        !screen
            .lines()
            .any(|line| line.trim_start().starts_with("THINKING-ONLY-THOUGHT")),
        "/thinking off folds individually opened reasoning:\n{screen}"
    );
    assert!(
        h.app.open_entries.is_empty(),
        "/thinking off clears the opened reasoning ids"
    );
}

/// The rendered scrollback is a stack of blocks: the user prompt sits on its own
/// background, padded one column left/right and one blank row top/bottom, and a
/// tool call renders its name with a status mark plus the tool-specific detail.
///
/// Regression: this catches the padding, background, and separator regressions
/// that unit tests on `render_block` alone can't — it asserts on the actual
/// terminal cells, backgrounds included.
#[tokio::test]
async fn transcript_renders_padded_blocks_with_per_kind_backgrounds() {
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "shell".into(),
            args: r#"{"command":"echo hi"}"#.into(),
        },
        MockReply::Text("done".into()),
    ])
    .await;
    h.submit("run it").await;
    // The lone tool call collapses behind its summary; fan it out so its box —
    // the surface these assertions check — renders.
    h.app.verbose = true;

    let mut term = Terminal::new(TestBackend::new(60, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let theme = &h.app.theme;

    // Columns 0..59 — the last column is the scrollbar track, not block content.
    let row_text = |y: u16| -> String {
        (0..59)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let bg_at = |x: u16, y: u16| buf.cell(Position::new(x, y)).unwrap().bg;
    let find_row = |needle: &str| (0..40).find(|&y| row_text(y).contains(needle));

    // Content is inset by the block's horizontal padding, on both sides.
    let pad = " ".repeat(crate::ui::BLOCK_PAD_X);
    let user_y = find_row("run it").expect("user prompt rendered");
    // Padded one column in, on the user background, filled to the block's width.
    assert!(
        row_text(user_y).starts_with(&format!(
            "{}{}run it",
            crate::ui::BORDER_BAR,
            " ".repeat(crate::ui::BLOCK_PAD_X - 1)
        )),
        "the bar, then the remaining padding"
    );
    for x in 0..59 {
        assert_eq!(bg_at(x, user_y), theme.user_bg, "user row bg at x={x}");
    }
    // Blank padded rows above and below the text close the block.
    assert_eq!(bg_at(0, user_y - 1), theme.user_bg, "top pad row");
    assert_eq!(bg_at(0, user_y + 1), theme.user_bg, "bottom pad row");
    assert_eq!(
        without_bar(&row_text(user_y - 1)),
        "",
        "top pad row is blank"
    );
    assert_eq!(
        without_bar(&row_text(user_y + 1)),
        "",
        "bottom pad row is blank"
    );

    // A blank separator row (terminal bg) sits between blocks.
    assert_ne!(bg_at(0, user_y + 2), theme.user_bg, "separator row");

    // The tool box: status mark + name on the header, command below it, on the
    // tool background — flush with the transcript's own content column, like
    // every other block.
    let tool_y = find_row("✓ shell").expect("tool header rendered");
    assert_eq!(
        bg_at(0, tool_y),
        theme.user_bg,
        "the call's box carries the tool background"
    );
    assert_eq!(
        bg_at(2, tool_y),
        theme.user_bg,
        "the box itself shares the prompt bg"
    );
    assert!(
        row_text(tool_y + 1).starts_with(&format!("{pad}echo hi")),
        "command line"
    );
    assert!(
        find_row("hi").is_some(),
        "command output rendered:\n{}",
        buffer_to_string(buf)
    );
}

/// Regression: meta lines, the thinking spinner, stats lines, and queued-message
/// badges each used to render their own ad-hoc chrome at column 0.
#[tokio::test]
async fn every_transcript_row_is_rendered_through_the_block_path() {
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "shell".into(),
            args: r#"{"command":"echo hi"}"#.into(),
        },
        MockReply::Text("done".into()),
    ])
    .await;
    h.submit("run it").await;
    h.app.transcript_mut().push(Entry::diff("+added"));
    h.app.registry.enqueue(
        hrdr_agent::MAIN_KEY,
        hrdr_agent::Envelope::user(hrdr_agent::Steer::plain("queued msg")),
    );

    let mut term = Terminal::new(TestBackend::new(60, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();

    // Only inspect the transcript viewport (above the input box).
    let transcript_rows = h.app.transcript_height;
    for y in 0..transcript_rows {
        let row: String = (0..59)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect();
        if row.trim().is_empty() {
            continue; // blank separator or a block's pad row
        }
        assert!(
            row.starts_with(' ') || row.starts_with(crate::ui::BORDER_BAR),
            "row {y} paints at column 0, outside the block: {row:?}"
        );
    }
}

/// A thinking block is just the thought: no `⠹ Thinking` spinner, no
/// `Thought: 1.2s` footer. The dimmer text already says whose voice it is, and
/// the loader above the input says a turn is running.
///
/// The elapsed time is still recorded on the entry — it's the only trace of how
/// long the model thought — it simply isn't drawn.
#[tokio::test]
async fn a_thinking_block_renders_no_label() {
    let mut h = Harness::new(vec![MockReply::TextWithReasoning {
        reasoning: "let me think".into(),
        text: "done".into(),
    }])
    .await;
    h.app.thinking = true; // this test renders the thought in full
    h.submit("go").await;

    let reasoning = h
        .app
        .transcript()
        .iter()
        .find_map(|e| match &e.kind {
            EntryKind::Reasoning { text, took_ms } => Some((text.clone(), *took_ms)),
            _ => None,
        })
        .expect("a reasoning entry");
    assert_eq!(reasoning.0, "let me think", "the thought, and nothing else");
    assert!(reasoning.1.is_some(), "the elapsed time is still recorded");

    // Neither label is on screen — while streaming, nor once finished.
    let mut term = Terminal::new(TestBackend::new(50, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("let me think"),
        "the thought renders:\n{screen}"
    );
    assert!(!screen.contains("Thought"), "a footer survived:\n{screen}");

    // Streaming shows no spinner label either.
    let mut h2 = Harness::new(vec![]).await;
    h2.app.thinking = true; // this half renders the thought too
    h2.app
        .transcript_mut()
        .push(Entry::reasoning("streaming thoughts"));
    h2.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    let mut term = Terminal::new(TestBackend::new(50, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h2.app)).unwrap();
    h2.app.scroll_offset = h2.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h2.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(screen.contains("streaming thoughts"), "{screen}");
    assert!(
        !screen.contains("Thinking"),
        "a spinner label survived:\n{screen}"
    );
}

/// A whitespace-only thinking block renders nothing either — no lone
/// `Thought: …` label over blank padding.
#[tokio::test]
async fn an_empty_thinking_block_renders_nothing() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("go"));
    h.app.push_entry(Entry::reasoning("   \n"));

    let mut term = Terminal::new(TestBackend::new(40, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(!screen.contains("Thought"), "{screen}");
}

/// An empty text delta must not open an assistant entry in the first place.
#[tokio::test]
async fn an_empty_text_delta_opens_no_entry() {
    let mut h = Harness::new(vec![]).await;
    let before = h.app.transcript().len();
    h.inject(hrdr_agent::AgentEvent::Text(String::new()));
    assert_eq!(
        h.app.transcript().len(),
        before,
        "an empty delta created a transcript entry"
    );
}

/// The per-turn stats line closes the turn's block instead of opening one of its
/// own: same background as the reply, above the `#N assistant` label.
#[tokio::test]
async fn the_stats_line_rides_on_the_turns_block() {
    let mut h = Harness::new(vec![MockReply::Text("all done".into())]).await;
    h.submit("run it").await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    // The first-save toast ("session saved as …") would cover the top rows this
    // test asserts on; it is transient chrome, so drop it before drawing.
    h.app.toasts = hjkl_holler::HollerBus::new();

    let mut term = Terminal::new(TestBackend::new(46, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);

    let row_of = |needle: &str| -> u16 {
        (0..30)
            .find(|&y| {
                (0..45)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap_or_else(|| panic!("no row containing {needle:?}:\n{screen}"))
    };
    let bg_at = |y: u16| buf.cell(Position::new(2, y)).unwrap().bg;

    let reply_y = row_of("all done");
    // The stats line closes the block in its one-line summary form (the
    // harness runs without /verbose): `✓ …s · N tokens`.
    let stats_y = row_of("tokens");

    // Inside the reply's block: same background, no separator between them.
    assert_eq!(
        bg_at(stats_y),
        bg_at(reply_y),
        "stats share the block:\n{screen}"
    );
    assert_ne!(bg_at(stats_y), h.app.theme.stats_bg, "no block of its own");
    // Ordering: the reply, then the stats that close its block.
    assert!(reply_y < stats_y, "stats follow the reply");
    // A user prompt block sits above, on its own background.
    assert_ne!(bg_at(reply_y), bg_at(row_of("run it")));
}

/// A user prompt is drawn exactly as it was typed — every character,
/// including markdown markers, angle brackets and leading spaces, stays —
/// while the model's reply is still rendered as markdown. The prompt is the
/// user's own text; parsing it as prose would rewrite what they sent. The two
/// keep the same foreground; only their backgrounds differ.
#[tokio::test]
async fn user_prompts_render_verbatim() {
    let mut h = Harness::new(vec![MockReply::Text("**reply** text".into())]).await;
    h.submit("**prompt** text").await;
    // A multi-line prompt cannot be typed here (Enter submits), so push it
    // the way the transcript holds it — this test is about the drawing.
    h.app.push_entry(Entry::user(
        "see __init__.py and <T> in Vec<T>\n    indented *.rs and 2*3*4",
    ));
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    // The status bar carries the auto-derived session name — the directory's
    // basename under the default `cwd` policy (a `msg` policy would echo the
    // first message). This test is about the transcript, so clear it.
    h.app.state_mut().name.clear();
    // The first-save toast would cover the top rows; drop it before drawing.
    h.app.toasts = hjkl_holler::HollerBus::new();

    // 40 rows: the three prompt/reply blocks plus the banner must all sit in
    // the viewport, or the row lookups below scroll off with the top.
    let mut term = Terminal::new(TestBackend::new(44, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);

    // The prompts keep every character they were typed with…
    assert!(
        screen.contains("**prompt** text"),
        "markdown markers lost:\n{screen}"
    );
    assert!(
        screen.contains("see __init__.py and <T> in Vec<T>"),
        "prompt damaged:\n{screen}"
    );
    assert!(
        screen.contains("    indented *.rs and 2*3*4"),
        "indentation or asterisks lost:\n{screen}"
    );
    // …while the reply is still markdown: its own `**` are gone.
    assert!(screen.contains("reply text"), "{screen}");

    let row_of = |needle: &str| {
        (0..40)
            .find(|&y| {
                (0..44)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap_or_else(|| panic!("no row containing {needle:?}:\n{screen}"))
    };
    let prompt_y = row_of("see __init__.py");
    let reply_y = row_of("reply text");

    // Column 2 is the first content column; the prompt's plain text and the
    // reply's bold span share the theme's text colour.
    let prompt_cell = buf.cell(Position::new(2, prompt_y)).unwrap();
    let reply_cell = buf.cell(Position::new(2, reply_y)).unwrap();
    assert_eq!(
        prompt_cell.fg, reply_cell.fg,
        "prompt and reply share a foreground"
    );

    // Indentation lands at the first content column: four spaces, then the
    // word — not collapsed and not reflowed.
    let indented_y = row_of("indented *.rs");
    assert_eq!(
        buf.cell(Position::new(2, indented_y)).unwrap().symbol(),
        " ",
        "the leading space is drawn"
    );
    assert_eq!(
        buf.cell(Position::new(6, indented_y)).unwrap().symbol(),
        "i",
        "the indent is four columns wide"
    );

    // No markdown styling in either prompt row; the reply's bold survives.
    let bold = |y: u16| {
        (0..44).any(|x| {
            buf.cell(Position::new(x, y))
                .is_some_and(|c| c.modifier.contains(ratatui::style::Modifier::BOLD))
        })
    };
    assert!(!bold(prompt_y), "the prompt is drawn plainly");
    assert!(!bold(indented_y), "the indented line is drawn plainly");
    assert!(bold(reply_y), "the reply is still markdown");

    // Only the background differs.
    assert_eq!(
        buf.cell(Position::new(2, prompt_y)).unwrap().bg,
        h.app.theme.user_bg
    );
    assert_eq!(
        buf.cell(Position::new(2, reply_y)).unwrap().bg,
        Color::Reset
    );
}

/// A queued message is drawn literally, like the prompt it will become: the
/// markdown markers, the angle brackets and the leading spaces of an indented
/// line all stay, so the queue shows what will be sent rather than a
/// rendering of it.
#[tokio::test]
async fn a_queued_prompt_is_drawn_literally() {
    let mut h = Harness::new(vec![]).await;
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("**bold** and <T>");
    h.press(KeyCode::Enter);
    h.type_str("    indented line");
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.pending(),
        ["**bold** and <T>\n    indented line"],
        "both lines are one queued message"
    );
    // The first-save toast would cover the top rows; drop it before drawing.
    h.app.toasts = hjkl_holler::HollerBus::new();

    let screen = h.render();
    assert!(
        screen.contains("**bold** and <T>"),
        "markdown markers lost:\n{screen}"
    );
    assert!(screen.contains("<T>"), "angle brackets lost:\n{screen}");
    assert!(
        screen.contains("    indented line"),
        "indentation lost:\n{screen}"
    );
}

/// At a narrow width a prompt keeps everything it was typed with, in order:
/// the blank line stays a blank row, a word longer than the width wraps
/// without losing or reordering a single character, and the wide character
/// still follows the word.
#[tokio::test]
async fn a_prompt_keeps_blank_lines_long_words_and_wide_characters_when_narrow() {
    let mut h = Harness::new(vec![]).await;
    let long = "pneumonoultramicroscopicsilicovolcanoconiosis";
    h.app
        .push_entry(Entry::user(format!("first line\n\n{long}\n世界")));
    h.app.toasts = hjkl_holler::HollerBus::new();

    let screen = h.render_w(24);
    let rows: Vec<&str> = screen.lines().collect();
    // The scrollbar rides the right edge of every transcript row; strip it
    // along with the bar and the padding to get the row's own text.
    fn strip(row: &str) -> &str {
        row.trim_start_matches(crate::ui::BORDER_BAR)
            .trim_end_matches(['█', '↑', '↓'])
            .trim()
    }
    let row_of = |needle: &str| {
        rows.iter()
            .position(|r| r.contains(needle))
            .unwrap_or_else(|| panic!("no row containing {needle:?}:\n{screen}"))
    };

    let first = row_of("first line");
    // A wide cell and the blank cell after it flatten as two symbols, so the
    // row is found by its first character.
    let wide = row_of("世");
    // The prompt's own blank line is the only blank row between its first
    // line and the word that follows — without it the search finds nothing.
    let blank = (first + 1..wide)
        .find(|&y| strip(rows[y]).is_empty())
        .unwrap_or_else(|| panic!("the blank line is gone:\n{screen}"));
    // Every wrapped row of the word, bar, padding and scrollbar stripped, in
    // order.
    let joined: String = rows[blank + 1..wide].iter().map(|r| strip(r)).collect();
    assert_eq!(
        joined, long,
        "the long word survives the wrap whole and in order:\n{screen}"
    );
}

/// Fenced code renders at the block's own indentation, with no language tag row
/// above it — it is the file's text, not a framed widget.
///
/// Regression: code blocks were padded into a solid rectangle (an extra leading
/// column) and prefixed with a dim `rs` tag line.
#[tokio::test]
async fn fenced_code_has_no_extra_indent_or_language_row() {
    let mut h = Harness::new(vec![MockReply::Text(
        "text\n\n```rs\nfn main() {\n    let x = 1;\n}\n```\n".into(),
    )])
    .await;
    h.submit("go").await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    // The first-save toast would cover the top rows; drop it before drawing.
    h.app.toasts = hjkl_holler::HollerBus::new();

    let mut term = Terminal::new(TestBackend::new(44, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);
    let rows: Vec<&str> = screen.lines().collect();

    let prose_y = rows
        .iter()
        .position(|l| l.contains("text"))
        .expect("prose rendered");
    let indent = |l: &str| l.len() - l.trim_start().len();

    // No `rs` tag row between the prose and the code.
    assert!(
        rows[prose_y + 1].contains("fn main()"),
        "a language row was inserted:\n{screen}"
    );
    // The code starts in the same column as the prose around it…
    assert_eq!(
        indent(rows[prose_y + 1]),
        indent(rows[prose_y]),
        "code is indented past the prose:\n{screen}"
    );
    // …and the file's own indentation is preserved exactly.
    assert_eq!(
        indent(rows[prose_y + 2]) - indent(rows[prose_y]),
        4,
        "the file's 4-space indent changed:\n{screen}"
    );
}

/// A blank separator row appears only between two *tinted* blocks. Their padded
/// rows carry their backgrounds, so a prompt and the tool call it triggered — or
/// two tool calls — would otherwise merge into one slab. A block on the terminal
/// background already begins and ends in a blank row, so it needs no separator
/// on either side.
///
/// Two untinted blocks are the other way round: each contributes a plain blank
/// pad row, and two is one too many between the model's thought and its output —
/// so one is dropped.
///
/// The "tool" blocks are `edit`/`replace` calls: they always render (they never
/// group), so each is its own tinted block — the fixture is about the separator
/// rows between blocks, not about tool grouping.
///
/// prompt │ tool │ tool │ thought │ tool │ output
///        ↑blank ↑blank ↑         ↑      ↑
#[tokio::test]
async fn separator_rows_appear_only_between_tinted_blocks() {
    let tool = |id: &str, name: &str, args: &str| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: name.into(),
            args: args.into(),
            result: format!("res-{id}"),
            ok: true,
            done: true, // the results are the row anchors below
        })
    };
    let mut h = Harness::new(vec![]).await;
    h.app.verbose = true;
    h.app.thinking = true; // the "thought" row is an anchor below
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("prompt"));
    h.app.push_entry(tool("a", "edit", r#"{"path":"edit-me"}"#));
    h.app
        .push_entry(tool("b", "replace", r#"{"path":"replace-me"}"#));
    h.app.push_entry(Entry::reasoning("thought"));
    h.app.push_entry(tool("c", "edit", r#"{"path":"edit-c"}"#));
    h.app.push_entry(Entry::assistant("output"));
    h.app
        .push_entry(tool("d", "replace", r#"{"path":"replace-d"}"#));

    let mut term = Terminal::new(TestBackend::new(40, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);

    let row_of = |needle: &str| -> u16 {
        (0..40)
            .find(|&y| {
                (0..39)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap_or_else(|| panic!("no row containing {needle:?}:\n{screen}"))
    };
    // Blank rows strictly between two blocks' content rows. Two blocks always
    // contribute their own bottom + top pad; a separator makes it three.
    let blank = |y: u16| {
        without_bar(
            &(0..39)
                .filter_map(|x| {
                    buf.cell(Position::new(x, y))
                        .map(|c| c.symbol().to_string())
                })
                .collect::<String>(),
        )
        .is_empty()
    };
    let gap = |from: u16, to: u16| (from + 1..to).filter(|&y| blank(y)).count();

    // Anchor on each block's *last* content row and the next block's first.
    let (prompt_end, a_end, b_end) = (row_of("prompt"), row_of("res-a"), row_of("res-b"));
    let (thought, c_end) = (row_of("thought"), row_of("res-c"));

    // Tinted → tinted: both blocks' pads, plus a separator row between them.
    assert_eq!(
        gap(prompt_end, row_of("edit-me")),
        3,
        "prompt → tool needs a separator:\n{screen}"
    );
    assert_eq!(
        gap(a_end, row_of("replace-me")),
        3,
        "tool → tool needs a separator:\n{screen}"
    );

    // Tinted → untinted and back: just the two pads, no separator.
    assert_eq!(gap(b_end, thought), 2, "tool → thought:\n{screen}");
    assert_eq!(
        gap(thought, row_of("edit-c")),
        2,
        "thought → tool:\n{screen}"
    );
    assert_eq!(gap(c_end, row_of("output")), 2, "tool → output:\n{screen}");
}

/// The model's thought and the output that follows it are separated by a single
/// blank row, not two.
///
/// Regression: each block contributes a blank padded row (below and above), and
/// with neither tinted they stacked into a two-row gap.
#[tokio::test]
async fn a_thought_and_the_output_after_it_share_one_blank_row() {
    let mut h = Harness::new(vec![]).await;
    h.app.verbose = true;
    h.app.thinking = true; // the "thinking here" row is an anchor below
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Reasoning {
        text: "thinking here".into(),
        took_ms: Some(1_100),
    }));
    h.app.push_entry(Entry::assistant("the output"));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "ls".into(),
        args: "{}".into(),
        result: "res".into(),
        ok: true,
        done: true,
    }));

    let mut term = Terminal::new(TestBackend::new(40, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);

    let row_of = |needle: &str| -> u16 {
        (0..30)
            .find(|&y| {
                (0..39)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap_or_else(|| panic!("no row containing {needle:?}:\n{screen}"))
    };
    let blank = |y: u16| {
        without_bar(
            &(0..39)
                .filter_map(|x| {
                    buf.cell(Position::new(x, y))
                        .map(|c| c.symbol().to_string())
                })
                .collect::<String>(),
        )
        .is_empty()
    };
    let gap = |from: u16, to: u16| (from + 1..to).filter(|&y| blank(y)).count();

    // Untinted → untinted: exactly one blank row.
    assert_eq!(
        gap(row_of("thinking here"), row_of("the output")),
        1,
        "thought → output:\n{screen}"
    );
    // Untinted → untinted: the summary keeps its top pad and the output above
    // it dropped its bottom pad, so the same one blank row separates them.
    assert_eq!(
        gap(row_of("the output"), row_of("Listed 1 directory")),
        1,
        "output → tool:\n{screen}"
    );
}

/// A tinted block at the end of the scrollback gets the same blank row it would
/// get before another tinted block, so it doesn't butt up against the input.
#[tokio::test]
async fn a_trailing_tinted_block_ends_with_a_blank_row() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("go"));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "c1".into(),
        name: "shell".into(),
        args: "{}".into(),
        result: "res".into(),
        ok: true,
        done: true, // the result row is the layout anchor below
    }));
    // The lone call collapses behind its summary; list it and open its member
    // body so its box — the surface these background assertions check —
    // renders.
    let entry = h.app.active_tool_entry("c1");
    h.app.active_tool_groups_mut().insert(entry);
    h.app.open_entries.insert(entry);

    let mut term = Terminal::new(TestBackend::new(40, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);

    let last_content = (0..h.app.transcript_height)
        .rev()
        .find(|&y| {
            (0..39)
                .filter_map(|x| {
                    buf.cell(Position::new(x, y))
                        .map(|c| c.symbol().to_string())
                })
                .collect::<String>()
                .contains("res")
        })
        .expect("tool output rendered");
    let bg_at = |y: u16| buf.cell(Position::new(2, y)).unwrap().bg;

    // The expanded section's own gap row closes the region on its surface —
    // its open body drops the bottom pad for it — and the layout's blank page
    // row closes the scrollback after it, so the tinted region never butts up
    // against the input.
    let section_bg = h.app.theme.activity_bg;
    assert_ne!(
        section_bg, h.app.theme.user_bg,
        "the region is not the tool block's own surface"
    );
    assert_eq!(
        bg_at(last_content + 1),
        section_bg,
        "the section's gap row closes the region on its surface:\n{screen}"
    );
    assert_eq!(
        bg_at(last_content + 2),
        Color::Reset,
        "a blank page row closes the scrollback:\n{screen}"
    );
}

/// The input pane is borderless, on the user prompt's background, with one blank
/// row above and below and two columns either side — the same chrome a
/// transcript block wears.
#[tokio::test]
async fn the_input_pane_matches_the_user_prompt_block() {
    let mut h = Harness::new(vec![]).await;
    h.type_str("hello world");

    let mut term = Terminal::new(TestBackend::new(50, 26)).unwrap();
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
    let text_y = (0..26)
        .find(|&y| row(y).contains("hello world"))
        .expect("the draft renders");
    let bg_at = |x: u16, y: u16| buf.cell(Position::new(x, y)).unwrap().bg;

    // No border glyphs anywhere on the pane.
    for y in text_y - 1..=text_y + 1 {
        let r = row(y);
        for ch in ['┌', '┐', '└', '┘', '│', '─'] {
            assert!(!r.contains(ch), "border glyph {ch:?} on row {y}:\n{screen}");
        }
    }

    // The prompt's background, across the full width and the padding rows.
    for x in [0, 2, 49] {
        for y in [text_y - 1, text_y, text_y + 1] {
            assert_eq!(bg_at(x, y), h.app.theme.user_bg, "({x},{y}):\n{screen}");
        }
    }
    // One blank row above and below the text.
    assert_eq!(without_bar(&row(text_y - 1)), "", "top padding:\n{screen}");
    assert_eq!(
        without_bar(&row(text_y + 1)),
        "",
        "bottom padding:\n{screen}"
    );
    // The bar, then the remaining padding column, then the text.
    assert!(
        row(text_y).starts_with(&format!("{}{}hello world", crate::ui::BORDER_BAR, " ")),
        "{screen}"
    );

    // The snug default (statusline_padded = false) puts the status line flush
    // under the input, so the row below the bottom padding is the bar itself.
    let below = row(text_y + 2);
    assert!(
        below.contains("local://test-model"),
        "the status bar sits directly below the input:\n{screen}"
    );
    assert_ne!(
        bg_at(2, text_y + 2),
        h.app.theme.user_bg,
        "and it is not tinted like the input pane:\n{screen}"
    );

    // Nothing below the pane but the status bar: the footer row is gone, so the
    // editor's mode and the draft size no longer render anywhere.
    assert!(!screen.contains("[TEXT]"), "no mode footer:\n{screen}");
    assert!(!screen.contains("11 ch"), "no draft-size footer:\n{screen}");
}

/// A transcript whose cumulative wrapped-row count exceeds `u16::MAX` must not
/// have its scroll math wrap around: `draw_transcript` keeps that accumulator
/// in `usize` to avoid overflow, but the cast down to ratatui's `u16`-only
/// scroll type has to saturate, not truncate.
///
/// Regression: `let total = *cum.last().unwrap_or(&0) as u16;` (and the other
/// cast sites) truncated instead of clamping, so a transcript taller than
/// 65535 rows wrapped `max_scroll` back down to a small, unrelated number —
/// snapping the scrollbar near the top of a long session instead of pinning
/// it near the bottom.
#[tokio::test]
async fn a_transcript_taller_than_u16_max_rows_does_not_wrap_the_scroll_math() {
    let mut h = Harness::new(vec![]).await;
    // A high cap so the transcript really does grow past 65535 rows instead
    // of being pruned back down.
    h.app.panes.set_scrollback(1_000_000);
    for i in 0..40_000 {
        h.app.push_entry(Entry::system(format!("line {i}")));
    }

    h.render(); // drives draw_transcript, which recomputes app.max_scroll

    assert!(
        h.app.max_scroll > 60_000,
        "max_scroll should saturate near u16::MAX for a transcript this tall, got {}",
        h.app.max_scroll
    );
}

/// A block whose entry has not changed is **reused**, not rebuilt — and a block
/// whose entry *has* changed is rebuilt.
///
/// This is the whole reason a long session stays responsive. A frame used to cost
/// the entire transcript: every entry's rows were re-cloned, re-measured, and then
/// handed to a `Paragraph` that re-wrapped the lot from the top and threw away
/// everything above the scroll. At a thousand entries that was ~26ms per frame —
/// and a frame is drawn on every keystroke — while past the old cache's 1024-entry
/// cap it collapsed to ~120ms, because each frame evicted what the next one needed.
///
/// Now each block is laid out once and shared by `Rc`, so a frame that changes
/// nothing hands the same rows back. Pointer identity is the proof: same pointer,
/// no re-render.
#[tokio::test]
async fn an_unchanged_block_is_reused_not_rerendered() {
    let mut h = Harness::new(vec![]).await;
    for i in 0..50 {
        h.app.push_entry(Entry::user(format!("message {i}")));
    }
    h.render();
    let first: Vec<Option<usize>> = (1..=50)
        .map(|idx| crate::ui::block_cache_ptr(h.app.render_cache_id, idx))
        .collect();
    assert!(
        first.iter().all(Option::is_some),
        "every entry should have been laid out once"
    );

    // A frame that changes nothing must not lay anything out again.
    h.render();
    let second: Vec<Option<usize>> = (1..=50)
        .map(|idx| crate::ui::block_cache_ptr(h.app.render_cache_id, idx))
        .collect();
    assert_eq!(first, second, "an idle frame must reuse every block");

    // Growing one entry — what streaming does, a token at a time — rebuilds that
    // block and leaves every other one alone.
    if let Some(EntryKind::User(text)) = h
        .app
        .panes
        .main_mut()
        .transcript_mut()
        .get_mut(10)
        .map(|e| &mut e.kind)
    {
        text.push_str(" and more");
    }
    h.app
        .panes
        .main_mut()
        .transcript_mut()
        .get_mut(10)
        .unwrap()
        .refresh_hash();
    h.render();
    let third: Vec<Option<usize>> = (1..=50)
        .map(|idx| crate::ui::block_cache_ptr(h.app.render_cache_id, idx))
        .collect();
    assert_ne!(
        second[9], third[9],
        "the entry that changed must be laid out again"
    );
    for (i, (before, after)) in second.iter().zip(&third).enumerate() {
        if i != 9 {
            assert_eq!(before, after, "entry {} was rebuilt for nothing", i + 1);
        }
    }
}

/// A `/theme` switch invalidates every cached block and the next render
/// rebuilds them with the new theme's colors — the bug that made old colors
/// persist in cached rows.
#[tokio::test]
async fn a_theme_switch_invalidates_transcript_cache() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.push_entry(Entry::user("hello"));
    h.app.push_entry(Entry::assistant("hi there"));

    // First render populates the block cache. Indices 2=user, 3=assistant
    // (0=header, 1=notice are the initial entries; the header is never cached).
    h.render();
    let before: Vec<Option<usize>> = (2..=3)
        .map(|idx| crate::ui::block_cache_ptr(h.app.render_cache_id, idx))
        .collect();
    assert!(
        before.iter().all(Option::is_some),
        "every entry should be cached after one render"
    );

    // Change theme via `/theme <name>` — goes through TuiHost::set_theme,
    // which now calls clear_transcript_cache().
    h.app.submit_input("/theme catppuccin-mocha".to_string());

    // Cache is now empty — old pointers should be gone.
    let after_cmd: Vec<Option<usize>> = (2..=3)
        .map(|idx| crate::ui::block_cache_ptr(h.app.render_cache_id, idx))
        .collect();
    assert!(
        after_cmd.iter().all(Option::is_none),
        "theme switch must clear the render cache: {after_cmd:?}"
    );

    // Re-render builds rows with the new theme.
    h.render();
    let after_render: Vec<Option<usize>> = (2..=3)
        .map(|idx| crate::ui::block_cache_ptr(h.app.render_cache_id, idx))
        .collect();
    assert!(
        after_render.iter().all(Option::is_some),
        "re-render after theme switch must repopulate the cache"
    );

    // Verify the rendered output actually shows the new theme's colors.
    let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let theme = &h.app.theme;
    let row_text = |y: u16| -> String {
        (0..59)
            .filter_map(|x| buf.cell(Position::new(x, y)).map(|c| c.symbol()))
            .collect()
    };
    let reply_y = (0..20)
        .find(|&y| row_text(y).contains("hi there"))
        .expect("assistant text visible after theme switch");
    // The assistant block has no background (Reset), but its text foreground
    // must be the new theme's assistant color.
    let cell = buf.cell(Position::new(2, reply_y)).unwrap();
    assert_eq!(
        cell.fg, theme.assistant,
        "assistant text should wear the new theme's assistant color after re-render"
    );
}

/// A tinted surface above the todo panel (a user prompt) gets the same
/// separator `flush` puts between two tinted transcript blocks: the block's
/// `┃` pad and the panel's must not stack with no blank between. The untinted
/// case already supplies its blank (the block's own bottom pad) — the panel's
/// bg section is preceded by exactly one blank line either way. In the compact
/// style neither the block nor the panel wears a pad row and no separator is
/// drawn: the panel's first row is the row under the prompt's text.
#[tokio::test]
async fn a_tinted_block_above_the_todo_panel_gets_the_separator() {
    const WIDTH: u16 = 60;
    for (style, layout) in [("comfy", None), ("compact", Some("compact"))] {
        let mut h = Harness::build_with_ui(
            vec![],
            50,
            hrdr_tools::SandboxMode::None,
            false,
            |_| {},
            |ui| ui.layout = layout.map(str::to_string),
        )
        .await;
        *h.app.todos.lock().unwrap() = vec![hrdr_agent::Todo {
            content: "SHIP IT NOW".to_string(),
            id: 7,
            status: "in_progress".to_string(),
            evidence: None,
            waits_on: None,
        }];
        h.app.push_entry(Entry::user("a user prompt"));

        let mut term = Terminal::new(TestBackend::new(WIDTH, 24)).unwrap();
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        let buf = term.backend().buffer();
        // Full rows, minus the scrollbar column (the transcript's scrollbar paints
        // there and is not part of any block).
        let row = |y: u16| -> String {
            (0..WIDTH - 1)
                .filter_map(|x| {
                    buf.cell(Position::new(x, y))
                        .map(|c| c.symbol().to_string())
                })
                .collect()
        };
        let content_y = (0..24)
            .find(|&y| row(y).contains("a user prompt"))
            .expect("the block content renders");
        let todo_y = (0..24)
            .find(|&y| row(y).contains("SHIP IT NOW"))
            .expect("the todo renders");
        if style == "compact" {
            assert_eq!(
                todo_y,
                content_y + 1,
                "compact: the panel sits flush under the prompt — no pad row, no \
                 separator: rows {content_y}..{todo_y}\n{}",
                buffer_to_string(buf)
            );
            continue;
        }
        // content → the block's ┃ bottom pad → the separator (an entirely blank
        // row) → the panel's ┃ top pad → todo content. Without the separator the
        // two pads would stack with no blank between (the reported "missing line").
        assert_eq!(todo_y, content_y + 4, "rows {content_y}..{todo_y}");
        assert!(
            row(content_y + 1).starts_with(crate::ui::BORDER_BAR),
            "row above the separator is the block's ┃ pad: {:?}",
            row(content_y + 1)
        );
        assert!(
            row(content_y + 2).trim().is_empty(),
            "the separator is a fully blank row: {:?}",
            row(content_y + 2)
        );
        assert!(
            row(content_y + 3).starts_with(crate::ui::BORDER_BAR),
            "row below the separator is the panel's ┃ pad: {:?}",
            row(content_y + 3)
        );
    }
}

/// A notice that follows a collapsed tool group keeps the plain blank above
/// its tint — the summary's bottom pad is dropped only for an UNtinted
/// follower, and a notice wears the tinted command background. Regression:
/// `entry_is_tinted` named only `User`/`Tool`, so the notice's tint began
/// directly under the summary's last row with no blank line above it.
#[tokio::test]
async fn a_notice_after_a_tool_group_keeps_a_plain_blank_above_its_tint() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    // A done shell call (groupable → collapses behind a summary), then a notice.
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "call-1".into(),
        name: "shell".into(),
        args: "echo hi".into(),
        result: "hi".into(),
        ok: true,
        done: true,
    }));
    h.app
        .push_entry(Entry::system("network issues".to_string()));

    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);
    // Columns 0..89 — the last column is the scrollbar track, not block content.
    let row = |y: u16| -> String {
        (0..89)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect()
    };
    let bg_at = |x: u16, y: u16| buf.cell(Position::new(x, y)).unwrap().bg;

    let notice_y = (0..30)
        .find(|&y| row(y).contains("network issues"))
        .expect("the notice renders");
    let command_bg = h.app.theme.command_bg;

    // The notice block itself: tinted top pad (blank) above the content, tinted
    // bottom pad below — the "1 blank, content, 1 blank" inside the tint.
    assert_eq!(
        bg_at(2, notice_y - 1),
        command_bg,
        "tinted top pad:\n{screen}"
    );
    assert_eq!(
        without_bar(&row(notice_y - 1)),
        "",
        "top pad is blank:\n{screen}"
    );
    assert_eq!(
        bg_at(2, notice_y + 1),
        command_bg,
        "tinted bottom pad:\n{screen}"
    );
    assert_eq!(
        without_bar(&row(notice_y + 1)),
        "",
        "bottom pad is blank:\n{screen}"
    );
    // The plain blank BEFORE the tint: the summary's kept bottom pad. With the
    // bug the tint started directly under the summary text — no blank above.
    assert_eq!(
        bg_at(2, notice_y - 2),
        Color::Reset,
        "plain blank above the tint:\n{screen}"
    );
    assert_eq!(
        without_bar(&row(notice_y - 2)),
        "",
        "and it is blank:\n{screen}"
    );
    // …and the row above that is the summary's own content.
    assert!(
        row(notice_y - 3).contains("Ran 1 command"),
        "the summary sits above the blank:\n{screen}"
    );
}
