//! Tool-call groups and thoughts: collapsing, expanding and keeping the view
//! steady while they do.

use super::*;

/// Collapsing an expanded tool group pulls its summary to the top of the
/// viewport rather than letting it slide.
///
/// Regression: `scroll_offset` is measured from the *bottom*, so shrinking the
/// transcript kept the view the same distance from the end — the block the user
/// was reading jumped up by however many rows it lost.
#[tokio::test]
async fn collapsing_a_tool_group_keeps_its_summary_at_the_top_of_the_view() {
    let long: String = (0..40).map(|i| format!("line {i}\n")).collect();
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("go"));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "c1".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: long,
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "c2".into(),
        name: "read".into(),
        args: r#"{"path":"x"}"#.into(),
        result: String::new(),
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::assistant("after"));
    // Enough filler that the transcript still overflows the viewport AFTER the
    // collapse — the pin-keeps-top behavior only exists for a scrolled-up view.
    for i in 0..20 {
        h.app.push_entry(Entry::assistant(format!("filler {i}")));
    }
    // The group is expanded: the calls fan out and the transcript is tall.
    let entry = h.app.active_tool_entry("c1");
    h.app.active_tool_groups_mut().insert(entry);

    let mut term = Terminal::new(TestBackend::new(40, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    // Scroll up until the group summary is on screen, mid-viewport.
    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let header_row = |term: &Terminal<TestBackend>| -> Option<u16> {
        let buf = term.backend().buffer();
        (0..20).find(|&y| {
            (0..39)
                .filter_map(|x| {
                    buf.cell(Position::new(x, y))
                        .map(|c| c.symbol().to_string())
                })
                .collect::<String>()
                .contains("ran 1 command · read 1 file")
        })
    };
    let before = header_row(&term).expect("group summary on screen");
    assert!(h.app.scroll_offset > 0, "the reader is scrolled up");

    // Click the summary: the group folds, and its top comes to the viewport's top.
    let (rect, _) = h.app.tool_hits.first().copied().expect("a tool hit rect");
    assert!(rect.contains(2, before));
    click_at(&mut h.app, 2, before);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let after = header_row(&term).expect("the summary is still on screen");
    let screen = buffer_to_string(term.backend().buffer());
    assert_eq!(
        after, before,
        "collapsing must keep the summary on the same screen row, not jump it:\n{screen}"
    );
}

/// Expanding a collapsed group must not scroll the view: the top of the
/// viewport stays focused on the same line, and the summary the click landed
/// on stays on the same screen row while the calls fan out beneath it.
///
/// Regression: the toggle pinned the entry's top to the TOP of the viewport,
/// so clicking a summary mid-viewport yanked the whole view up to it.
#[tokio::test]
async fn expanding_a_tool_group_keeps_the_viewport_on_the_same_line() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::user("go"));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "c1".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: "LONG-RESULT".into(),
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "c2".into(),
        name: "read".into(),
        args: r#"{"path":"x"}"#.into(),
        result: String::new(),
        ok: true,
        done: true,
    }));
    // Enough filler that the transcript overflows the viewport.
    for i in 0..20 {
        h.app.push_entry(Entry::assistant(format!("filler {i}")));
    }

    let mut term = Terminal::new(TestBackend::new(40, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    // Scroll up: the summary sits mid-viewport, not at the top.
    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let row_of = |term: &Terminal<TestBackend>, needle: &str| -> u16 {
        let buf = term.backend().buffer();
        (0..20)
            .find(|&y| {
                (0..39)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap_or_else(|| panic!("no row containing {needle:?}"))
    };
    let before = row_of(&term, "ran 1 command · read 1 file");
    assert!(
        before > 2,
        "the summary should be mid-viewport for this test, got row {before}"
    );
    assert!(h.app.scroll_offset > 0, "the reader is scrolled up");

    // Click the summary: the group expands, and the summary stays put.
    let (rect, _) = h.app.tool_hits.first().copied().expect("a tool hit rect");
    assert!(rect.contains(2, before));
    click_at(&mut h.app, 2, before);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let after = row_of(&term, "ran 1 command · read 1 file");
    let screen = buffer_to_string(term.backend().buffer());
    assert_eq!(
        after, before,
        "expanding must keep the summary on the same screen row:\n{screen}"
    );
    assert!(
        screen.contains("LONG-RESULT"),
        "the call fanned out below the summary:\n{screen}"
    );
}

/// A running call renders only its group's summary — the live preview is
/// `/verbose` territory — and its output folds behind the summary once it
/// completes. When several calls run at once, none of their bodies show;
/// expanding the group reveals every call.
#[tokio::test]
async fn a_running_call_renders_only_its_summary_until_expanded() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let tool = |id: &str, name: &str, done: bool| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: name.into(),
            args: "{}".into(),
            result: if done {
                format!("result-{id}")
            } else {
                format!("partial-{id}")
            },
            ok: true,
            done,
        })
    };

    // The first call lands and runs: it is its own summary, and its streaming
    // output stays hidden until the group is expanded or `/verbose` is on.
    h.app.push_entry(tool("a", "shell", false));
    let screen = h.render();
    assert!(
        screen.contains("running 1 command"),
        "a running lone call gets a summary:\n{screen}"
    );
    assert!(
        !screen.contains("partial-a"),
        "a running call shows no live preview:\n{screen}"
    );

    // A second call arrives while the first still runs: both join the summary,
    // and neither call's body shows.
    h.app.push_entry(tool("b", "read", false));
    let screen = h.render();
    assert!(
        screen.contains("running 1 command · reading 1 file"),
        "the new call updates the summary, it does not open a new entry:\n{screen}"
    );
    assert!(
        !screen.contains("partial-a") && !screen.contains("partial-b"),
        "no running call previews outside `/verbose`:\n{screen}"
    );

    // The calls finish; everything folds behind the settled summary.
    h.app.transcript_mut().iter_mut().for_each(|e| {
        if let EntryKind::Tool { done, result, .. } = &mut e.kind {
            *done = true;
            result.push_str("done");
        }
    });
    let screen = h.render();
    assert!(
        screen.contains("ran 1 command · read 1 file"),
        "the settled summary keeps the merged sections:\n{screen}"
    );
    assert!(
        !screen.contains("done"),
        "finished calls fold behind the summary:\n{screen}"
    );

    // Expanding reveals every call — the newest included — as a child item.
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);
    let screen = h.render();
    assert!(
        screen.contains("✓ shell") && screen.contains("✓ read"),
        "expanding shows the calls inside the summary:\n{screen}"
    );
}

/// A summary update rewrites only the rows it owns: when a new call joins an
/// open group — or the group settles — the summary row is the only one that
/// changes; every other row of the buffer is untouched, so the render cannot
/// jump or flicker while the summary counts up. (The group chunk is rebuilt
/// fresh each frame; the guarantee is that the rebuild is layout-stable.)
#[tokio::test]
async fn a_tool_summary_update_rewrites_only_its_own_row() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let tool = |id: &str, name: &str, done: bool| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: name.into(),
            args: "{}".into(),
            result: String::new(),
            ok: true,
            done,
        })
    };
    for i in 0..6 {
        h.app
            .push_entry(Entry::assistant(format!("filler {i}\nline\nline\nline")));
    }

    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    h.app.push_entry(tool("a", "shell", false));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let before = term.backend().buffer().clone();

    // A second call joins the group: the summary counts it in place — nothing
    // else moves, because a collapsed group renders no call bodies.
    h.app.push_entry(tool("b", "read", false));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let joined = term.backend().buffer().clone();
    let summary_row = screen_row_of(&term, "running 1 command · reading 1 file")
        .expect("the summary is on screen");
    assert_eq!(
        changed_rows(&before, &joined),
        vec![summary_row],
        "a merged running call must touch only the summary row"
    );

    // A completed call joining folds instead: the summary counts it, and
    // nothing else moves at all — the height is unchanged.
    h.app.push_entry(tool("c", "shell", true));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let joined2 = term.backend().buffer().clone();
    let summary_row = screen_row_of(&term, "running 2 commands · reading 1 file")
        .expect("the summary is on screen");
    assert_eq!(
        changed_rows(&joined, &joined2),
        vec![summary_row],
        "a folded merge must touch only the summary row"
    );

    // Settling: the summary goes past tense — it was already the group's only
    // row, so the view does not move. The row-exact guarantee only covers
    // height-preserving updates; assert the summary settled and no spinner
    // remains.
    h.app.transcript_mut().iter_mut().for_each(|e| {
        if let EntryKind::Tool { done, .. } = &mut e.kind {
            *done = true;
        }
    });
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let settled = buffer_to_string(term.backend().buffer());
    assert!(
        settled.contains("ran 2 commands · read 1 file"),
        "the settled summary keeps the merged sections:\n{settled}"
    );
    assert!(
        !settled.contains("⠹"),
        "settling stops the summary's spinner:\n{settled}"
    );
}

/// An expanded group's settled calls render in full — one expansion level, no
/// per-call preview truncation.
#[tokio::test]
async fn an_expanded_group_renders_settled_calls_in_full() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let long: String = (0..20)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: long,
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "b".into(),
        name: "read".into(),
        args: r#"{"path":"x"}"#.into(),
        result: "SHORT".into(),
        ok: true,
        done: true,
    }));
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);

    let mut term = Terminal::new(TestBackend::new(60, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("line 0"),
        "the head of a long settled result renders in full:\n{screen}"
    );
    assert!(
        screen.contains("line 19"),
        "the tail of a long settled result renders in full:\n{screen}"
    );
    assert!(
        !screen.contains("earlier line(s)"),
        "no preview truncation marker on settled calls:\n{screen}"
    );
    assert!(screen.contains("SHORT"), "a short result renders in full");
}

/// Clicking a rendered call inside an expanded group collapses the whole group
/// back to its summary line.
#[tokio::test]
async fn clicking_a_call_inside_an_expanded_group_collapses_the_group() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let long: String = (0..20)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: long,
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "b".into(),
        name: "read".into(),
        args: r#"{"path":"x"}"#.into(),
        result: "SHORT".into(),
        ok: true,
        done: true,
    }));
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);

    let mut term = Terminal::new(TestBackend::new(60, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let call_row = screen_row_of(&term, "line 19").expect("the rendered call on screen");
    click_at(&mut h.app, 5, call_row);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        h.app.tool_groups.is_empty(),
        "clicking a rendered call collapses the group"
    );
    assert!(
        screen.contains("ran 1 command · read 1 file"),
        "the summary remains visible:\n{screen}"
    );
    assert!(
        !screen.contains("line 19") && !screen.contains("SHORT"),
        "all calls fold back behind the summary:\n{screen}"
    );
}

/// A still-running call inside an expanded group keeps its live tail while it
/// streams; settling switches it to its full output.
#[tokio::test]
async fn a_running_call_in_an_expanded_group_shows_its_live_tail() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let long: String = (0..20)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: long,
        ok: true,
        done: false,
    }));
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);

    let mut term = Terminal::new(TestBackend::new(60, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("live · 12 earlier line(s)"),
        "a running call shows its live tail marker:\n{screen}"
    );
    assert!(
        !screen.contains("line 0"),
        "older output is trimmed while running:\n{screen}"
    );
    assert!(
        screen.contains("line 19"),
        "the newest output is visible:\n{screen}"
    );
}

/// `/verbose` renders grouped calls in full regardless of whether the group is
/// in `tool_groups`.
#[tokio::test]
async fn verbose_renders_long_grouped_calls_in_full_regardless_of_group_state() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let long: String = (0..20)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: long,
        ok: true,
        done: true,
    }));
    assert!(h.app.tool_groups.is_empty());
    h.app.verbose = true;

    let mut term = Terminal::new(TestBackend::new(60, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("line 0") && screen.contains("line 19"),
        "/verbose renders the full call regardless of group state:\n{screen}"
    );
}

/// Clicking a padding gap between an expanded group's call boxes — not a call,
/// not the summary — folds the whole group back to its summary line.
#[tokio::test]
async fn clicking_a_gap_between_calls_collapses_the_group() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: "{}".into(),
        result: "RESULT-A".into(),
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "b".into(),
        name: "read".into(),
        args: "{}".into(),
        result: "RESULT-B".into(),
        ok: true,
        done: true,
    }));
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);

    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        buffer_to_string(term.backend().buffer()).contains("RESULT-A"),
        "the group is expanded"
    );
    // The row below the summary text is the summary's own bottom pad — the gap
    // between the summary and the first call's box.
    let summary_row =
        screen_row_of(&term, "ran 1 command · read 1 file").expect("the summary on screen");
    click_at(&mut h.app, 5, summary_row + 1);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(h.app.tool_groups.is_empty(), "a gap click folds the group");
    assert!(
        !screen.contains("RESULT-A"),
        "the calls fold behind the summary:\n{screen}"
    );
}

/// A hidden thought's summary updates in place too: settling from
/// `⠹ Thinking for 1s` to `✓ Thought for 1m 32s` rewrites the summary
/// row and nothing else, so the render cannot jump while the thought finishes.
#[tokio::test]
async fn a_thinking_summary_update_rewrites_only_its_own_row() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    for i in 0..6 {
        h.app
            .push_entry(Entry::assistant(format!("filler {i}\nline\nline\nline")));
    }
    h.app.push_entry(Entry::now(EntryKind::Reasoning {
        text: "a private thought\nsecond line".into(),
        took_ms: None,
    }));

    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let before = term.backend().buffer().clone();
    assert!(
        screen_row_of(&term, "Thinking for").is_some(),
        "the running summary is on screen"
    );

    // Settle the thought: the summary flips to the check form, in place.
    h.app.transcript_mut().iter_mut().for_each(|e| {
        if let EntryKind::Reasoning { took_ms, .. } = &mut e.kind {
            *took_ms = Some(92_000);
        }
    });
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let after = term.backend().buffer().clone();
    let summary_row =
        screen_row_of(&term, "Thought for 1m 32s").expect("the settled summary is on screen");
    assert_eq!(
        changed_rows(&before, &after),
        vec![summary_row],
        "settling a thought must touch only its summary row"
    );
}

/// The rows whose cell contents differ between two rendered buffers.
fn changed_rows(a: &Buffer, b: &Buffer) -> Vec<u16> {
    (0..a.area.height.min(b.area.height))
        .filter(|&y| {
            (0..a.area.width.min(b.area.width)).any(|x| {
                a.cell(Position::new(x, y)).map(|c| c.symbol())
                    != b.cell(Position::new(x, y)).map(|c| c.symbol())
            })
        })
        .collect()
}

/// A hidden thought folds behind a summary entry — `✓ Thought for 1m 32s` —
/// that expands to the full thought on click and folds back behind the
/// summary on a second click, exactly like a tool group's summary.
#[tokio::test]
async fn a_hidden_thought_folds_behind_a_summary_and_expands_on_click() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Reasoning {
        text: "SECRET-THOUGHT".into(),
        took_ms: Some(92_000),
    }));
    h.app.push_entry(Entry::assistant("the answer"));

    // Level 0: one summary line — the thought itself stays hidden.
    let screen = h.render();
    let summary_row = line_index_of(&screen, "Thought for 1m 32s")
        .unwrap_or_else(|| panic!("the summary line:\n{screen}"));
    assert!(
        !screen.contains("SECRET-THOUGHT"),
        "the thought stays folded:\n{screen}"
    );

    // Click the summary: the full thought replaces it (the same block
    // `/thinking on` would render), and a click anywhere on it folds it back.
    click_at(&mut h.app, 2, summary_row);
    let screen = h.render();
    assert!(
        screen.contains("SECRET-THOUGHT"),
        "clicking the summary opens the thought:\n{screen}"
    );
    assert!(
        !screen.contains("Thought for 1m 32s"),
        "the block replaces the summary while open, like /thinking on:\n{screen}"
    );

    // Click it again: folded back behind the summary.
    let thought_row = line_index_of(&screen, "SECRET-THOUGHT")
        .unwrap_or_else(|| panic!("the open thought:\n{screen}"));
    click_at(&mut h.app, 2, thought_row);
    let screen = h.render();
    assert!(
        !screen.contains("SECRET-THOUGHT"),
        "a second click folds the thought back:\n{screen}"
    );
}

/// Clicking a *streaming* thought's summary opens it and keeps it open as more
/// tokens arrive. Its content hash changes with every chunk, so the open state
/// keys on the entry's index — keyed on the hash, the next token would silently
/// fold the open thought back to its summary.
#[tokio::test]
async fn an_open_streaming_thought_stays_open_as_it_streams() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Reasoning {
        text: "the first words".into(),
        took_ms: None,
    }));

    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let summary_row =
        screen_row_of(&term, "Thinking for").expect("the streaming summary on screen");
    click_at(&mut h.app, 2, summary_row);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        buffer_to_string(term.backend().buffer()).contains("the first words"),
        "clicking opens the streaming thought"
    );

    // More tokens arrive: the text grows and the content hash changes.
    h.app.transcript_mut().iter_mut().for_each(|e| {
        if let EntryKind::Reasoning { text, .. } = &mut e.kind {
            text.push_str(", and more words keep coming");
            e.refresh_hash();
        }
    });
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("and more words keep coming"),
        "the streamed text renders:\n{screen}"
    );
    assert!(
        !screen.contains("Thinking for"),
        "the thought stays open — no summary, no auto-close:\n{screen}"
    );
}

/// While a thought is still streaming it reads `⠹ Thinking for 1s` with the
/// loader mark; once it settles the mark becomes ✓ and the summary reads
/// `✓ Thought for 1m 32s` — the same verb change and marks a tool
/// group's summary uses.
#[tokio::test]
async fn a_running_thought_reads_thinking_with_the_loader_mark() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Reasoning {
        text: "a thought".into(),
        took_ms: None,
    }));
    let screen = h.render();
    assert!(
        screen.contains("Thinking for"),
        "running reads Thinking, not Thought:\n{screen}"
    );
    assert!(
        !screen.contains("Thought for"),
        "the settled form appears only after the block ends:\n{screen}"
    );
    assert!(
        !screen.contains("✓ Thinking"),
        "the running mark is the loader, not the check:\n{screen}"
    );

    // Settle it: the check appears and the verb flips.
    h.app.transcript_mut().iter_mut().for_each(|e| {
        if let EntryKind::Reasoning { took_ms, .. } = &mut e.kind {
            *took_ms = Some(92_000);
        }
    });
    let screen = h.render();
    assert!(
        screen.contains("✓ Thought for 1m 32s"),
        "settled reads ✓ Thought for …:\n{screen}"
    );
}

/// The summary line keeps one blank pad row above it (its own top pad, the
/// previous block having dropped its bottom pad against it) and one below it,
/// so an expanded group's first call never sits flush against the summary line.
#[tokio::test]
async fn a_tool_summary_keeps_one_pad_row_above_and_below() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::assistant("context"));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: "{}".into(),
        result: "RESULT-A".into(),
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "b".into(),
        name: "read".into(),
        args: "{}".into(),
        result: "RESULT-B".into(),
        ok: true,
        done: true,
    }));

    // Collapsed: the summary is the group's first row, one blank under it.
    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let row_of = |needle: &str| -> u16 {
        (0..30)
            .find(|&y| {
                (0..59)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap_or_else(|| panic!("no row containing {needle:?}"))
    };
    let blank = |y: u16| {
        (0..59)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect::<String>()
            .trim()
            .is_empty()
    };
    let summary = row_of("ran 1 command · read 1 file");
    // The row above the summary is its own top pad — the previous block dropped
    // its bottom pad against it — and text sits above that, so the group adds
    // no extra gap above the line.
    assert!(
        blank(summary - 1),
        "one pad row above the summary:\n{}",
        buffer_to_string(buf)
    );
    assert!(
        !blank(summary - 2),
        "the row above that is the previous block's text — no group pad:\n{}",
        buffer_to_string(buf)
    );
    assert!(!blank(summary), "the summary row itself holds text");
    assert!(
        blank(summary + 1),
        "one blank row under the summary:\n{}",
        buffer_to_string(buf)
    );

    // Expanded: summary, one blank, then the first call's box.
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let row_of = |needle: &str| -> u16 {
        (0..30)
            .find(|&y| {
                (0..59)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap_or_else(|| panic!("no row containing {needle:?}"))
    };
    let blank = |y: u16| {
        (0..59)
            .filter_map(|x| {
                buf.cell(Position::new(x, y))
                    .map(|c| c.symbol().to_string())
            })
            .collect::<String>()
            .trim()
            .is_empty()
    };
    let summary = row_of("ran 1 command · read 1 file");
    let result_a = row_of("RESULT-A");
    assert!(
        blank(summary + 1),
        "one blank row under the summary:\n{}",
        buffer_to_string(buf)
    );
    assert!(
        result_a > summary + 1,
        "the first call starts below the blank, not flush against the summary:\n{}",
        buffer_to_string(buf)
    );
    // The blank before the box is on the page — the box's tint starts below
    // it, on the box's own top pad.
    let bg_at = |y: u16| buf.cell(Position::new(2, y)).unwrap().bg;
    assert_eq!(
        bg_at(summary + 1),
        Color::Reset,
        "the blank before the box is on the page:\n{}",
        buffer_to_string(buf)
    );
    assert_eq!(
        bg_at(summary + 2),
        h.app.theme.user_bg,
        "the box tint starts below the page blank:\n{}",
        buffer_to_string(buf)
    );
}

/// A run of tool calls groups behind one `{mark} called N tools · ran 2
/// commands · read 1 file` summary line — the only collapsed mode. Clicking
/// the summary renders every call in full; clicking it again folds the group
/// back behind the summary. There is no intermediate one-liner state.
#[tokio::test]
async fn tool_groups_collapse_behind_a_summary_and_expand_on_click() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls -la"}"#.into(),
        result: "RESULT-A".into(),
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "b".into(),
        name: "read".into(),
        args: r#"{"path":"x.rs"}"#.into(),
        result: "RESULT-B".into(),
        ok: true,
        done: true,
    }));

    // Level 0: one summary line — the calls themselves are hidden.
    let screen = h.render();
    assert!(
        screen.contains("ran 1 command · read 1 file"),
        "the summary leads with the per-call sections:\n{screen}"
    );
    assert!(
        !screen.contains("RESULT-A") && !screen.contains("RESULT-B"),
        "no call bodies while collapsed:\n{screen}"
    );

    // Click the summary → fully expanded: every call renders in full.
    let (rect, _) = h.app.tool_hits.first().copied().expect("a tool hit rect");
    click_at(&mut h.app, rect.x + 2, rect.y + 1);
    let screen = h.render();
    assert!(
        screen.contains("RESULT-A") && screen.contains("RESULT-B"),
        "both calls render in full once the group is expanded:\n{screen}"
    );

    // Click the summary again → folded back behind it.
    click_at(&mut h.app, rect.x + 2, rect.y + 1);
    let screen = h.render();
    assert!(
        screen.contains("ran 1 command · read 1 file"),
        "the group folds back behind the summary:\n{screen}"
    );
    assert!(
        !screen.contains("RESULT-A"),
        "the calls hide again:\n{screen}"
    );
}

/// A described shell call shows its description on the header row and its raw
/// command beneath it once its activity section is expanded; a click on the call
/// inside a section the reader expanded collapses the whole section, like every
/// other grouped call (under `/verbose` the section stays open). A call without
/// a description still renders its command inline, and the collapsed group
/// summary is unchanged.
#[tokio::test]
async fn clicking_a_described_shell_call_collapses_its_section_and_verbose_shows_the_command() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls -la","description":"List files"}"#.into(),
        result: "RESULT-A".into(),
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "b".into(),
        name: "shell".into(),
        args: r#"{"command":"echo plain"}"#.into(),
        result: "RESULT-B".into(),
        ok: true,
        done: true,
    }));

    // Collapsed: the group summary stands alone, as before.
    let screen = h.render();
    assert!(
        screen.contains("ran 2 commands"),
        "the collapsed summary is unchanged:\n{screen}"
    );
    assert!(
        !screen.contains("List files") && !screen.contains("ls -la"),
        "no call rows while collapsed:\n{screen}"
    );

    // Expanded: the described call shows its description and its raw command
    // below it; the plain call still shows its command.
    let head = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(head);
    let screen = h.render();
    assert!(
        screen.contains("✓ shell List files"),
        "the description labels the call:\n{screen}"
    );
    assert!(
        screen.contains("ls -la"),
        "the raw command shows beneath the description header:\n{screen}"
    );
    assert!(
        screen.contains("RESULT-A"),
        "the result still shows:\n{screen}"
    );
    assert!(
        screen.contains("echo plain"),
        "a shell call without a description keeps its command inline:\n{screen}"
    );

    // Clicking the described call collapses the whole activity section instead
    // of toggling its command preview in place (one expansion level).
    let row = line_index_of(&screen, "List files").expect("the call's header row");
    click_at(&mut h.app, 2, row);
    let screen = h.render();
    assert!(
        !h.app.active_tool_group_is_open(head),
        "clicking a described shell call folds its section"
    );
    assert!(
        screen.contains("ran 2 commands") && !screen.contains("List files"),
        "the section folded behind its summary rather than opening the preview:\n{screen}"
    );

    // `/verbose` shows the described call's raw command.
    h.submit("/verbose on").await;
    let screen = h.render();
    assert!(
        screen.contains("List files") && screen.contains("ls -la"),
        "/verbose shows the described call's command:\n{screen}"
    );
}

/// Regression: expanding an activity section reveals a described shell call's
/// raw command — continuation lines included — while the collapsed section
/// summary stays compact and the call header keeps its description.
#[tokio::test]
async fn expanded_activity_section_shows_a_described_shell_calls_raw_command() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls -la\necho continued","description":"List files"}"#.into(),
        result: "RESULT-A".into(),
        ok: true,
        done: true,
    }));

    // Collapsed: the summary stands alone — no description, command or output.
    let screen = h.render();
    assert!(
        screen.contains("ran 1 command"),
        "the collapsed summary is compact:\n{screen}"
    );
    for hidden in ["List files", "ls -la", "echo continued", "RESULT-A"] {
        assert!(
            !screen.contains(hidden),
            "{hidden} hidden while collapsed:\n{screen}"
        );
    }

    // Expanded: the description header, its raw command with continuation lines,
    // and its output all show in order.
    let head = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(head);
    let screen = h.render();
    let row_of = |needle: &str| {
        line_index_of(&screen, needle)
            .unwrap_or_else(|| panic!("no row containing {needle:?}:\n{screen}"))
    };
    assert!(
        row_of("✓ shell List files") < row_of("ls -la")
            && row_of("ls -la") < row_of("echo continued")
            && row_of("echo continued") < row_of("RESULT-A"),
        "description, command, continuation and output in order:\n{screen}"
    );
}

/// `/thinking off` folds the reader's opened thoughts but leaves `/verbose`'s
/// described shell command visible — that fold is not reasoning state.
#[tokio::test]
async fn thinking_off_folds_a_thought_but_keeps_a_described_shell_calls_command_open() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::reasoning("THOUGHT-BODY"));
    let thought_id = h.app.transcript().last().unwrap().id();
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls -la","description":"List files"}"#.into(),
        result: "RESULT-A".into(),
        ok: true,
        done: true,
    }));
    h.app.open_entries.insert(thought_id);
    let section_head =
        hrdr_transcript::activity_section_head(h.app.transcript(), h.app.transcript().len() - 1)
            .map(|index| h.app.transcript()[index].id())
            .expect("the call belongs to an activity section");
    h.app.active_tool_groups_mut().insert(section_head);
    h.submit("/verbose on").await;

    let screen = h.render();
    assert!(
        screen.contains("THOUGHT-BODY") && screen.contains("ls -la"),
        "both folds start open:\n{screen}"
    );

    h.submit("/thinking off").await;
    let screen = h.render();
    assert!(
        !screen.contains("THOUGHT-BODY"),
        "/thinking off folds the opened thought:\n{screen}"
    );
    assert!(
        screen.contains("ls -la") && screen.contains("List files"),
        "/thinking off leaves the described shell call open under /verbose:\n{screen}"
    );
    assert!(
        h.app.open_entries.is_empty(),
        "no stale entry ids remain open: {:?}",
        h.app.open_entries
    );
}

/// `/verbose` shows everything, including a described shell call's raw command.
#[tokio::test]
async fn verbose_on_shows_a_described_shell_calls_command() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls -la","description":"List files"}"#.into(),
        result: "RESULT-A".into(),
        ok: true,
        done: true,
    }));
    let screen = h.render();
    assert!(
        !screen.contains("ls -la"),
        "a described call starts folded:\n{screen}"
    );

    h.submit("/verbose on").await;
    let screen = h.render();
    assert!(
        screen.contains("List files") && screen.contains("ls -la"),
        "/verbose shows the described call's command:\n{screen}"
    );
}

/// `edit`/`replace` calls break a tool run — they always render in full — so
/// two tool groups sandwiching one of each stay two groups, with the
/// always-full calls as distinct standalone entries between them:
///
///     summary of 6 calls · edit · replace · summary of 6 calls
///
/// Regression: the groups must not merge across the always-full calls, and the
/// calls must not fold into either group.
#[tokio::test]
async fn edit_and_replace_break_the_group_into_standalone_entries() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let tool = |id: &str, name: &str| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: name.into(),
            args: "{}".into(),
            result: String::new(),
            ok: true,
            done: true,
        })
    };
    for i in 0..6 {
        h.app.push_entry(tool(&format!("a{i}"), "shell"));
    }
    h.app.push_entry(tool("e1", "edit"));
    h.app.push_entry(tool("r1", "replace"));
    for i in 0..6 {
        h.app.push_entry(tool(&format!("b{i}"), "shell"));
    }

    let mut term = Terminal::new(TestBackend::new(60, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);

    let row_of = |needle: &str| -> Vec<u16> {
        (0..24)
            .filter(|&y| {
                (0..59)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .collect()
    };
    let summaries = row_of("ran 6 commands");
    assert_eq!(
        summaries.len(),
        2,
        "one summary per six-call run:\n{screen}"
    );
    let edit = row_of("✓ edit");
    let replace = row_of("✓ replace");
    assert_eq!(
        edit.len(),
        1,
        "the edit renders as its own entry:\n{screen}"
    );
    assert_eq!(
        replace.len(),
        1,
        "the replace renders as its own entry:\n{screen}"
    );
    assert!(
        summaries[0] < edit[0] && edit[0] < replace[0] && replace[0] < summaries[1],
        "summary · edit · replace · summary, in order:\n{screen}"
    );
}

/// Visible entries — a thinking block, the model's output — bound a tool group
/// exactly like an `edit`/`replace` call does; only absorbable (invisible)
/// entries merge a run. So a turn of
///
///     thinking · 6 calls · edit · replace · replace · thinking · output
///
/// renders as thinking, the 6-call summary, the three always-full calls as
/// their own entries, then the closing thinking and the reply.
#[tokio::test]
async fn visible_entries_bound_a_tool_group() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    // Open both thoughts so they render as visible entries — without
    // `/verbose`, which would also expand the tool group and push the summary
    // off a 40-row viewport.
    let tool = |id: &str, name: &str| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: name.into(),
            args: "{}".into(),
            result: String::new(),
            ok: true,
            done: true,
        })
    };
    h.app.push_entry(Entry::reasoning("thinking about it"));
    for i in 0..6 {
        h.app.push_entry(tool(&format!("a{i}"), "shell"));
    }
    h.app.push_entry(tool("e1", "edit"));
    h.app.push_entry(tool("r1", "replace"));
    h.app.push_entry(tool("r2", "replace"));
    h.app.push_entry(Entry::reasoning("thinking again"));
    h.app.push_entry(Entry::assistant("the output"));
    h.app.open_entries.insert(h.app.transcript()[0].id());
    h.app.open_entries.insert(h.app.transcript()[10].id());

    let mut term = Terminal::new(TestBackend::new(60, 40)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);
    let row_of = |needle: &str| -> u16 {
        (0..40)
            .find(|&y| {
                (0..59)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap_or_else(|| panic!("no row containing {needle:?}:\n{screen}"))
    };
    let rows_with = |needle: &str| -> Vec<u16> {
        (0..40)
            .filter(|&y| {
                (0..59)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .collect()
    };
    let replaces = rows_with("✓ replace");
    assert_eq!(
        replaces.len(),
        2,
        "both replace calls render as their own entries:\n{screen}"
    );
    assert_eq!(
        rows_with("ran 6 commands").len(),
        1,
        "the six calls fold into one summary:\n{screen}"
    );
    assert!(
        row_of("ran 6 commands") < row_of("thinking about it")
            && row_of("thinking about it") < row_of("✓ edit")
            && row_of("✓ edit") < replaces[0]
            && replaces[0] < replaces[1]
            && replaces[1] < row_of("thinking again")
            && row_of("thinking again") < row_of("the output"),
        "summary · thinking · edit · replace · replace · thinking · output:\n{screen}"
    );
}

/// Collapsing an expanded tool group by clicking a child call pins the group
/// summary's top row, not the clicked child call's row — pinning to the child
/// row below the summary would slide the viewport down by that gap while
/// scrolled up.
#[tokio::test]
async fn collapsing_a_group_from_a_child_call_pins_the_summary_row() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let tool = |id: &str, result: String| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: "shell".into(),
            args: "{}".into(),
            result,
            ok: true,
            done: true,
        })
    };
    h.app.push_entry(Entry::reasoning("thinking about it"));
    let long = "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\nline 9".to_string();
    h.app.push_entry(tool("a", long.clone()));
    h.app.push_entry(tool("b", long.clone()));
    // Expand the group so every call renders as its own block under the summary.
    let head_entry = h.app.transcript()[0].id();
    h.app.active_tool_groups_mut().insert(head_entry);
    let mut term = Terminal::new(TestBackend::new(60, 50)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    let head = hrdr_transcript::activity_section_head(h.app.transcript(), 1).unwrap();
    let summary_top = h
        .app
        .tool_hits
        .iter()
        .find(|(_, target)| *target == crate::ui::ChunkTarget::SectionSummary(head))
        .map(|(r, _)| r.y)
        .expect("the group summary has a clickable rect");
    let call_row = h
        .app
        .tool_hits
        .iter()
        .find(|(_, target)| *target == crate::ui::ChunkTarget::Entry(2))
        .map(|(r, _)| r.y)
        .expect("the child call block has a clickable rect");
    assert!(
        call_row > summary_top,
        "the clicked call sits below the summary — the pin must not use its row"
    );

    h.app.click_transcript(1, call_row);
    assert!(
        h.app.tool_groups.is_empty(),
        "clicking the child call collapses the group"
    );
    assert_eq!(
        h.app.pending_scroll_entry,
        Some(crate::ui::ChunkTarget::SectionSummary(head))
    );
    assert_eq!(
        h.app.pending_scroll_row,
        Some(summary_top),
        "the pin row is the summary's top, not the click row below it"
    );
}

/// With the summary scrolled above the viewport, a click on a rendered child
/// still resolves the child's own target, collapses the section, and pins
/// nothing to the child's row (there is no visible summary row to hold).
#[tokio::test]
async fn clicking_a_child_with_a_scrolled_off_summary_collapses_without_pinning() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let long = (1..=20)
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let tool = |id: &str, result: &str| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: "shell".into(),
            args: "{}".into(),
            result: result.into(),
            ok: true,
            done: true,
        })
    };
    h.app.push_entry(tool("a", &long));
    h.app.push_entry(tool("b", &long));
    let head = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(head);

    let mut term = Terminal::new(TestBackend::new(60, 12)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        !h.app
            .tool_hits
            .iter()
            .any(|(_, target)| *target == crate::ui::ChunkTarget::SectionSummary(0)),
        "the summary is scrolled off the viewport"
    );
    let (child_rect, child_target) = h
        .app
        .tool_hits
        .iter()
        .copied()
        .find(|(_, target)| matches!(target, crate::ui::ChunkTarget::Entry(_)))
        .expect("a rendered child is visible");

    click_at(&mut h.app, child_rect.x + 2, child_rect.y);
    assert!(
        h.app.tool_groups.is_empty(),
        "clicking the visible child collapses the section"
    );
    assert_eq!(
        child_target,
        crate::ui::ChunkTarget::Entry(1),
        "the visible child resolves by its own target"
    );
    assert_eq!(
        h.app.pending_scroll_entry, None,
        "no summary row is visible to pin to"
    );
    assert_eq!(h.app.pending_scroll_row, None);
}

/// Expanding a folded thought inside a section pins its own child chunk, not
/// the section summary that shares its head index.
#[tokio::test]
async fn expanding_a_thought_child_pins_the_child_not_the_summary() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Reasoning {
        text: "THOUGHT-BODY".into(),
        took_ms: Some(1_500),
    }));
    let long = (1..=30)
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: long,
        ok: true,
        done: true,
    }));
    // The section head is the thought at index 0; expanding it renders the
    // mixed section with the thought folded behind its own child summary.
    let head = h.app.transcript()[0].id();
    h.app.active_tool_groups_mut().insert(head);

    let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buffer = term.backend().buffer().clone();
    let summary_row = (0..20)
        .find(|&y| {
            (0..59)
                .filter_map(|x| {
                    buffer
                        .cell(Position::new(x, y))
                        .map(|cell| cell.symbol().to_string())
                })
                .collect::<String>()
                .contains("ran 1 command")
        })
        .expect("the section summary is on screen");
    let (child_rect, _) = h
        .app
        .tool_hits
        .iter()
        .copied()
        .find(|(_, target)| *target == crate::ui::ChunkTarget::Entry(0))
        .expect("the thought child has its own hit target");
    assert!(
        child_rect.y > summary_row,
        "the thought child sits below the summary"
    );

    click_at(&mut h.app, child_rect.x + 2, child_rect.y);
    assert_eq!(
        h.app.pending_scroll_entry,
        Some(crate::ui::ChunkTarget::Entry(0)),
        "pinning a child targets the child chunk, not the summary"
    );
    assert_eq!(h.app.pending_scroll_row, Some(child_rect.y));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("THOUGHT-BODY"),
        "the clicked thought child opened:\n{screen}"
    );
    let after_summary_row = (0..20)
        .find(|&y| {
            (0..59)
                .filter_map(|x| {
                    term.backend()
                        .buffer()
                        .cell(Position::new(x, y))
                        .map(|cell| cell.symbol().to_string())
                })
                .collect::<String>()
                .contains("ran 1 command")
        })
        .expect("the section summary stays on screen");
    assert_eq!(
        after_summary_row, summary_row,
        "the summary stays put instead of jumping to the child's row:\n{screen}"
    );
}

/// Tool-only turns leave an empty assistant marker in the transcript; the
/// marker renders nothing, so the tool runs on either side of it merge into
/// one group — 3 + 2 + 6 calls become a single `ran 7 commands · read 4
/// files` summary rather than three. Only an `edit`/`replace` (or a visible
/// entry) breaks a run, and the absorbed turn markers keep their `#N
/// assistant` `/goto` labels at their transcript positions when the group is
/// expanded.
#[tokio::test]
async fn tool_runs_merge_across_invisible_turn_markers() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let tool = |id: &str, name: &str| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: name.into(),
            args: "{}".into(),
            result: format!("result-{id}"),
            ok: true,
            done: true,
        })
    };
    // Round 1: 1 shell + 2 reads; round 2: 1 shell + 1 read; round 3:
    // 5 shells + 1 read — 11 calls, 7 commands, 4 files, in the user's
    // exact mix, with an empty assistant turn between the rounds.
    for (id, name) in [("a0", "shell"), ("a1", "read"), ("a2", "read")] {
        h.app.push_entry(tool(id, name));
    }
    h.app.push_entry(Entry::assistant(""));
    for (id, name) in [("b0", "shell"), ("b1", "read")] {
        h.app.push_entry(tool(id, name));
    }
    h.app.push_entry(Entry::assistant(""));
    for (id, name) in [
        ("c0", "shell"),
        ("c1", "shell"),
        ("c2", "shell"),
        ("c3", "shell"),
        ("c4", "shell"),
        ("c5", "read"),
    ] {
        h.app.push_entry(tool(id, name));
    }

    // Collapsed: one merged summary, with the runs' own counts gone.
    let screen = h.render();
    assert!(
        screen.contains("ran 7 commands · read 4 files"),
        "the three runs merge into one summary:\n{screen}"
    );
    for split in ["ran 3 commands", "ran 2 commands", "ran 6 commands"] {
        assert!(
            !screen.contains(split),
            "no per-run summary {split:?}:\n{screen}"
        );
    }

    // Expanded: every call renders inside the group, in order — the turn
    // markers between the rounds render nothing of their own now.
    h.app.verbose = true;
    let mut term = Terminal::new(TestBackend::new(60, 120)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let screen = buffer_to_string(buf);
    let row_of = |needle: &str| -> u16 {
        (0..120)
            .find(|&y| {
                (0..59)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap_or_else(|| panic!("no row containing {needle:?}:\n{screen}"))
    };
    assert!(
        screen.contains("result-a0") && screen.contains("result-c5"),
        "every call renders:\n{screen}"
    );
    // The runs' calls stay in order across the invisible turn markers.
    assert!(
        row_of("result-a2") < row_of("result-b0") && row_of("result-b1") < row_of("result-c0"),
        "each round's calls stay in order:\n{screen}"
    );
    assert!(
        !screen.contains("assistant"),
        "the turn markers render nothing:\n{screen}"
    );
}

/// Expanding or collapsing a tool group while following the newest output must
/// not scroll away from the bottom: the view is already pinned there, and
/// there's nothing to keep in place. (The summary is the only group toggle —
/// clicking a call toggles just that call — so the group must stay in view for
/// the collapse half.)
#[tokio::test]
async fn collapsing_while_following_stays_at_the_bottom() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    // Filler so the transcript overflows the viewport — "following" is real.
    for i in 0..8 {
        h.app
            .push_entry(Entry::assistant(format!("filler {i}\nline\nline\nline")));
    }
    let tool = |id: &str| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: "shell".into(),
            args: "{}".into(),
            result: String::new(),
            ok: true,
            done: true,
        })
    };
    // The group sits at the bottom; its expanded calls fit, so the summary
    // stays on screen while following.
    h.app.push_entry(tool("a"));
    h.app.push_entry(tool("b"));

    let mut term = Terminal::new(TestBackend::new(40, 16)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert_eq!(h.app.scroll_offset, 0, "following the newest output");

    // Expand, then fold it back — either way the view stays pinned to the
    // bottom.
    let (rect, _) = h.app.tool_hits.first().copied().expect("a tool hit rect");
    click_at(&mut h.app, 2, rect.y);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert_eq!(h.app.scroll_offset, 0, "still following after expanding");
    let (rect, _) = h.app.tool_hits.first().copied().expect("a tool hit rect");
    click_at(&mut h.app, 2, rect.y);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert_eq!(h.app.scroll_offset, 0, "still following after collapsing");
}
