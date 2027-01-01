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
                .contains("Ran 1 command · Read 1 file")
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

/// Expanding a collapsed group lists its members without moving the view: the
/// summary the click landed on stays on the same screen row while the rows
/// appear beneath it, and opening one member body keeps the viewport steady too.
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
    let before = row_of(&term, "Ran 1 command · Read 1 file");
    assert!(
        before > 2,
        "the summary should be mid-viewport for this test, got row {before}"
    );
    assert!(h.app.scroll_offset > 0, "the reader is scrolled up");

    // Click the summary: the members are listed, and the summary stays put.
    let (rect, _) = h.app.tool_hits.first().copied().expect("a tool hit rect");
    assert!(rect.contains(2, before));
    click_at(&mut h.app, 2, before);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let after = row_of(&term, "Ran 1 command · Read 1 file");
    let screen = buffer_to_string(term.backend().buffer());
    assert_eq!(
        after, before,
        "listing must keep the summary on the same screen row:\n{screen}"
    );
    assert!(
        screen.contains("▸ ✓ shell: ls") && screen.contains("▸ ✓ read: x"),
        "one row per member appeared below the summary:\n{screen}"
    );

    // Open the first member's body from its row: the row stays put and the
    // body opens beneath it.
    let row = row_of(&term, "▸ ✓ shell: ls");
    click_at(&mut h.app, 2, row);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert_eq!(
        row_of(&term, "▾ ✓ shell: ls"),
        row,
        "opening a member holds its row on the same screen row:\n{screen}"
    );
    assert!(
        screen.contains("LONG-RESULT"),
        "the member's body opened below its row:\n{screen}"
    );
}

/// A running call renders its group's summary with the in-flight member as the
/// live tail — no spinner and no past-tense count, so the summary counts only
/// finished work — and its output folds behind the summary once it completes.
/// With nothing settled the row wears its neutral mark and the live phrase
/// (`· ▸ Running a command…`, then `· ▸ Reading a file…` as the newer call
/// arrives); when several calls run at once, none of their bodies show;
/// expanding the group reveals every call, each running row with its own
/// spinner and the live tail still on the summary header.
#[tokio::test]
async fn a_running_call_renders_only_its_summary_until_expanded() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let tool = |id: &str, name: &str, args: &str, done: bool| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: name.into(),
            args: args.into(),
            result: if done {
                format!("result-{id}")
            } else {
                format!("partial-{id}")
            },
            ok: true,
            done,
        })
    };
    let spinner_on_screen =
        |screen: &str| crate::ui::SPINNER.iter().any(|mark| screen.contains(*mark));

    // The first call lands and runs: its section is the summary row alone — the
    // neutral mark, its live tail and no spinner — and its streaming output
    // stays hidden until the group is expanded or `/verbose` is on.
    h.app
        .push_entry(tool("a", "shell", r#"{"command":"ls"}"#, false));
    let screen = h.render();
    assert!(
        !screen.contains("running 1 command"),
        "the summary names no work in flight:\n{screen}"
    );
    assert!(
        !spinner_on_screen(&screen),
        "the summary line wears no spinner:\n{screen}"
    );
    assert!(
        screen
            .lines()
            .any(|line| line.trim_start().starts_with('·')),
        "the summary row stands with its neutral mark:\n{screen}"
    );
    assert!(
        screen.contains("· ▸ Running a command…"),
        "the summary line names the running call in the present tense:\n{screen}"
    );
    assert!(
        !screen.contains("partial-a"),
        "a running call shows no live preview:\n{screen}"
    );

    // A second call arrives while the first still runs: both join the one
    // section, the live tail names the newest call, neither call's past-tense
    // count appears, and neither call's body shows.
    h.app
        .push_entry(tool("b", "read", r#"{"path":"x"}"#, false));
    let screen = h.render();
    assert!(
        !screen.contains("running 2 commands")
            && !screen.contains("running 1 command")
            && !screen.contains("reading 1 file"),
        "the summary counts no call in flight:\n{screen}"
    );
    assert!(
        screen
            .lines()
            .any(|line| line.trim_start().starts_with('·')),
        "the summary row still stands with its neutral mark:\n{screen}"
    );
    assert!(
        screen.contains("· ▸ Reading x…"),
        "the live tail follows the newest call in flight:\n{screen}"
    );
    assert!(
        !screen.contains("partial-a") && !screen.contains("partial-b"),
        "no running call previews outside `/verbose`:\n{screen}"
    );

    // The calls finish; everything folds behind the settled summary and the
    // live tail is replaced by the past-tense counts.
    h.app.transcript_mut().iter_mut().for_each(|e| {
        if let EntryKind::Tool { done, result, .. } = &mut e.kind {
            *done = true;
            result.push_str("done");
        }
    });
    let screen = h.render();
    assert!(
        screen.contains("Ran 1 command · Read 1 file"),
        "the settled summary keeps the merged sections:\n{screen}"
    );
    assert!(
        !screen.contains("▸ Reading x…"),
        "the live tail is gone once the section settles:\n{screen}"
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

/// A summary update rewrites only the rows it owns: when a call joins in
/// flight the live tail switches to it, when a settled call joins the summary
/// counts it up, and when the rest settle the live tail is replaced by their
/// counts — every time only the summary row changes; every other row of the
/// buffer is untouched, so the render cannot jump or flicker while the summary
/// counts up. (The group chunk is rebuilt fresh each frame; the guarantee is
/// that the rebuild is layout-stable.)
#[tokio::test]
async fn a_tool_summary_update_rewrites_only_its_own_row() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let tool = |id: &str, name: &str, args: &str, done: bool| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: name.into(),
            args: args.into(),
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
    h.app
        .push_entry(tool("a", "shell", r#"{"command":"ls"}"#, false));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let before = term.backend().buffer().clone();
    let running = buffer_to_string(&before);
    assert!(
        !crate::ui::SPINNER
            .iter()
            .any(|mark| running.contains(*mark)),
        "a call in flight puts no spinner on the summary:\n{running}"
    );
    assert!(
        running.contains("· ▸ Running a command…"),
        "the running call is the summary's live tail:\n{running}"
    );

    // A second call joins the group while it is still running: the live tail
    // switches to the newer call and nothing else moves.
    h.app
        .push_entry(tool("b", "read", r#"{"path":"x"}"#, false));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let joined = term.backend().buffer().clone();
    let joined_screen = buffer_to_string(&joined);
    assert!(
        joined_screen.contains("· ▸ Reading x…"),
        "the live tail follows the newest call:\n{joined_screen}"
    );
    let live_row =
        screen_row_of(&term, "· ▸ Reading x…").expect("the live tail's summary row is on screen");
    assert_eq!(
        changed_rows(&before, &joined),
        vec![live_row],
        "a call joining in flight must touch only the summary row"
    );

    // A settled call joining counts in place: the summary counts it in the
    // past tense beside the live tail, and nothing else moves — a collapsed
    // group renders no call bodies, so the height is unchanged.
    h.app
        .push_entry(tool("c", "shell", r#"{"command":"ls"}"#, true));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let counted = term.backend().buffer().clone();
    let summary_row = screen_row_of(&term, "✓ Ran 1 command · ▸ Reading x…")
        .expect("the settled summary is on screen");
    assert_eq!(
        changed_rows(&joined, &counted),
        vec![summary_row],
        "a settled call joining must touch only the summary row"
    );

    // Settling the rest: the live tail is replaced by the past-tense counts —
    // it was already the group's only row, so the view does not move. The
    // row-exact guarantee only covers height-preserving updates; assert the
    // summary settled and no spinner remains.
    h.app.transcript_mut().iter_mut().for_each(|e| {
        if let EntryKind::Tool { done, .. } = &mut e.kind {
            *done = true;
        }
    });
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let settled = buffer_to_string(term.backend().buffer());
    assert!(
        settled.contains("Ran 2 commands · Read 1 file"),
        "the settled summary keeps the merged sections:\n{settled}"
    );
    assert!(
        !settled.contains("▸ Reading x…"),
        "the live tail is gone once the section settles:\n{settled}"
    );
    assert!(
        !crate::ui::SPINNER
            .iter()
            .any(|mark| settled.contains(*mark)),
        "nothing on the settled summary spins:\n{settled}"
    );
}

/// A listed section shows one row per settled call and no bodies; opening a
/// member renders its settled result in full — one expansion level, no
/// per-call preview truncation.
#[tokio::test]
async fn a_listed_group_shows_rows_and_an_opened_call_renders_in_full() {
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
        screen.contains("▸ ✓ shell: ls") && screen.contains("▸ ✓ read: x"),
        "the listed section shows one row per call:\n{screen}"
    );
    assert!(
        !screen.contains("line 0") && !screen.contains("SHORT"),
        "no call body shows until its member is opened:\n{screen}"
    );

    // Opening the shell member renders its tall result in full; the read stays
    // closed behind its row.
    let call = h.app.active_tool_entry("a");
    h.app.open_entries.insert(call);
    h.app.invalidate_transcript_view();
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
    assert!(
        !screen.contains("SHORT"),
        "the other member stays closed:\n{screen}"
    );
}

/// Clicking a member's row opens that member's body alone and leaves the list
/// and the other members as they were; a second click on the row closes it. A
/// click on the open body closes that member too, never the list.
#[tokio::test]
async fn clicking_a_member_row_toggles_only_that_member() {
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
    let row = screen_row_of(&term, "▸ ✓ shell: ls").expect("the shell row on screen");
    click_at(&mut h.app, 5, row);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("line 19"),
        "clicking the row opens that member's body:\n{screen}"
    );
    assert!(
        !screen.contains("SHORT"),
        "the other member stays closed:\n{screen}"
    );
    assert!(
        h.app.active_tool_group_is_open(entry),
        "the list stays open"
    );
    assert!(
        screen.contains("▾ ✓ shell: ls"),
        "the opened member's caret turns round:\n{screen}"
    );

    // A click on the opened body closes the member, not the whole list.
    let body_row = screen_row_of(&term, "line 19").expect("the open body on screen");
    click_at(&mut h.app, 5, body_row);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        h.app.active_tool_group_is_open(entry),
        "clicking an open body leaves the list up"
    );
    assert!(
        !screen.contains("line 19"),
        "the member body closed:\n{screen}"
    );

    // Opening it again from the row, then closing it from the row.
    click_at(&mut h.app, 5, row);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        buffer_to_string(term.backend().buffer()).contains("line 19"),
        "the row opens the member again"
    );
    click_at(&mut h.app, 5, row);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        !screen.contains("line 19") && screen.contains("▸ ✓ shell: ls"),
        "a second click on the row closes the member again:\n{screen}"
    );
}

/// A still-running call's row shows the spinner mark, and its opened body keeps
/// its live tail while it streams; settling switches it to its full output.
#[tokio::test]
async fn a_running_call_in_a_listed_group_shows_its_live_tail() {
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
        screen.contains("shell: ls"),
        "the running member has its one-line row:\n{screen}"
    );
    assert!(
        crate::ui::SPINNER
            .iter()
            .any(|mark| screen.contains(&format!("{mark} shell: ls"))),
        "the running member's row wears the spinner mark:\n{screen}"
    );
    assert!(
        !screen.contains("line 19"),
        "no live output until the member is opened:\n{screen}"
    );

    h.app.open_entries.insert(entry);
    h.app.invalidate_transcript_view();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("live · 12 earlier line(s)"),
        "a running call's open body shows its live tail marker:\n{screen}"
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

/// A click on the blank separator row between two member rows folds the list
/// back to its summary; a blank row inside an open member body never does — it
/// closes that member at most, and the list stays up.
#[tokio::test]
async fn a_separator_click_folds_the_list_but_a_blank_inside_a_member_body_does_not() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: "RESULT-A\n\nAFTER-BLANK".into(),
        ok: true,
        done: true,
    }));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "b".into(),
        name: "read".into(),
        args: r#"{"path":"x"}"#.into(),
        result: "RESULT-B".into(),
        ok: true,
        done: true,
    }));
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);

    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    // Open the shell member so its body — with a blank output row inside it —
    // sits between its row and the gap row that follows.
    let row = screen_row_of(&term, "▸ ✓ shell: ls").expect("the shell row on screen");
    click_at(&mut h.app, 5, row);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("RESULT-A") && screen.contains("AFTER-BLANK"),
        "the opened body rendered its output:\n{screen}"
    );
    let first_line = screen_row_of(&term, "RESULT-A").expect("the body's first output row");
    let blank_row = first_line + 1;
    let blank_rendered = (0..59)
        .filter_map(|x| {
            term.backend()
                .buffer()
                .cell(Position::new(x, blank_row))
                .map(|c| c.symbol().to_string())
        })
        .collect::<String>();
    assert!(
        blank_rendered.trim().is_empty(),
        "row {blank_row} is the blank line inside the open body:\n{screen}"
    );

    // That blank row belongs to the open body: clicking it closes the member,
    // and the list stays listed.
    click_at(&mut h.app, 5, blank_row);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        h.app.active_tool_group_is_open(entry),
        "a blank row inside an open member body never folds the list"
    );

    // The gap row between the two member rows is its own target: clicking it
    // folds the list back to its summary.
    let gap = h
        .app
        .tool_hits
        .iter()
        .find(|(_, target)| matches!(target, crate::ui::ChunkTarget::ActivityListGap(_)))
        .map(|(rect, _)| *rect)
        .expect("the gap row between the member rows has a hit rect");
    click_at(&mut h.app, gap.x + 5, gap.y);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        h.app.tool_groups.is_empty(),
        "a click on the gap between list lines folds the list"
    );
    assert!(
        screen.contains("Ran 1 command · Read 1 file")
            && !screen.contains("▸ ✓ shell")
            && !screen.contains("AFTER-BLANK"),
        "the list folded back behind its summary:\n{screen}"
    );
}

/// A hidden thought's summary updates in place: while the thought streams it
/// shows the live tail — `· ▸ Thinking…`, no `Thinking for`, no spinner — and
/// settling it to `✓ Thought for 1m 32s` rewrites the summary row and nothing
/// else, so the render cannot jump while the thought finishes.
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
    let streaming = buffer_to_string(&before);
    assert!(
        !streaming.contains("Thinking for") && !streaming.contains("Thought for"),
        "nothing has settled, so the summary counts nothing:\n{streaming}"
    );
    assert!(
        !crate::ui::SPINNER
            .iter()
            .any(|mark| streaming.contains(*mark)),
        "the summary line wears no spinner:\n{streaming}"
    );
    assert!(
        streaming
            .lines()
            .any(|line| line.trim_start().starts_with('·')),
        "the summary row stands with its neutral mark:\n{streaming}"
    );
    assert!(
        streaming.contains("· ▸ Thinking…"),
        "the streaming thought is the summary's live tail:\n{streaming}"
    );

    // Settle the thought: the summary flips to the check form, in place, and
    // the live tail gives way to the past-tense count.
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
    assert!(
        !buffer_to_string(&after).contains("▸ Thinking…"),
        "the live tail is gone once the thought settles"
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
/// that lists its one-line row on click; clicking the row opens the full
/// thought, and clicking the summary folds the list back. Exactly like a tool
/// group's summary.
#[tokio::test]
async fn a_hidden_thought_folds_behind_a_summary_and_lists_on_click() {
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

    // Click the summary: the member is listed as one row, its body still shut.
    click_at(&mut h.app, 2, summary_row);
    let screen = h.render();
    let row = line_index_of(&screen, "▸ thinking — SECRET-THOUGHT · 1m 32s")
        .unwrap_or_else(|| panic!("the thought's row:\n{screen}"));
    assert!(
        screen.contains("Thought for 1m 32s"),
        "the summary line stays above the list:\n{screen}"
    );
    assert!(
        !screen
            .lines()
            .any(|line| line.trim_start().starts_with("SECRET-THOUGHT")),
        "the thought body stays shut while only listed:\n{screen}"
    );

    // Click the row: the full thought opens under it, the caret turns round.
    click_at(&mut h.app, 2, row);
    let screen = h.render();
    assert!(
        screen
            .lines()
            .any(|line| line.trim_start().starts_with("SECRET-THOUGHT")),
        "clicking the row opens the thought:\n{screen}"
    );
    assert!(
        screen.contains("▾ thinking — SECRET-THOUGHT · 1m 32s"),
        "the opened row's caret turns round:\n{screen}"
    );

    // Click the summary: the list folds, body and all.
    let list_summary = line_index_of(&screen, "Thought for 1m 32s")
        .unwrap_or_else(|| panic!("the summary line:\n{screen}"));
    click_at(&mut h.app, 2, list_summary);
    let screen = h.render();
    assert!(
        !screen.contains("SECRET-THOUGHT") && !screen.contains("thinking —"),
        "a summary click folds the list and its open body:\n{screen}"
    );
    assert!(
        screen.contains("Thought for 1m 32s"),
        "the summary remains:\n{screen}"
    );
    assert!(
        h.app.open_entries.is_empty(),
        "folding closes the open bodies"
    );
}

/// Clicking a *streaming* thought's row opens it and keeps it open as more
/// tokens arrive. Its content hash changes with every chunk, so the open state
/// keys on the entry's identity — keyed on the hash, the next token would
/// silently fold the open thought back behind its row.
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
    // Nothing has settled yet, so the summary row wears only its neutral mark
    // (with the live `▸ Thinking…` tail); its own click target is what lists
    // the member.
    let head = hrdr_transcript::activity_section_head(h.app.transcript(), 0).unwrap();
    let summary_row = h
        .app
        .tool_hits
        .iter()
        .find(|(_, target)| *target == crate::ui::ChunkTarget::SectionSummary(head))
        .map(|(rect, _)| rect.y)
        .expect("the section summary has a clickable rect");
    click_at(&mut h.app, 2, summary_row);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let row =
        screen_row_of(&term, "▸ thinking — the first words").expect("the thought's row on screen");
    click_at(&mut h.app, 2, row);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        buffer_to_string(term.backend().buffer())
            .lines()
            .any(|line| line.trim_start().starts_with("the first words")),
        "clicking the row opens the streaming thought"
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
        screen.lines().any(|line| line
            .trim_start()
            .starts_with("the first words, and more words keep coming")),
        "the streamed text renders in the still-open body:\n{screen}"
    );
    assert!(
        screen.contains("▾ thinking — the first words"),
        "the open row stays open and tracks the text:\n{screen}"
    );
}

/// A streaming thought shows the live tail on its summary line — no spinner,
/// no `Thinking for` — and once it settles the line reads `✓ Thought for 1m
/// 32s`. What the turn is doing when no member is in flight is the turn status
/// row's and the member row's business.
#[tokio::test]
async fn a_streaming_thought_reads_as_thinking_until_it_settles() {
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
        !screen.contains("Thinking for") && !screen.contains("Thought for"),
        "nothing has settled, so the summary counts nothing:\n{screen}"
    );
    assert!(
        !crate::ui::SPINNER.iter().any(|mark| screen.contains(*mark)),
        "the summary line wears no loader:\n{screen}"
    );
    assert!(
        screen
            .lines()
            .any(|line| line.trim_start().starts_with('·')),
        "the summary row stands with its neutral mark:\n{screen}"
    );
    assert!(
        screen.contains("· ▸ Thinking…"),
        "the streaming thought is the live tail:\n{screen}"
    );

    // Settle it: the check appears, the past-tense summary with it, and the
    // live tail is gone.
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
    assert!(
        !screen.contains("▸ Thinking…"),
        "the live tail is gone once the thought settles:\n{screen}"
    );
}

/// An updating section names its in-flight member in the present tense on the
/// summary line — `✓ Read 1 memory · ▸ Editing a memory…` — keeps that tail on
/// the summary header when the section is listed, and folds the live tail into
/// its past-tense count once the member settles (`✓ Read 1 memory · Updated 1
/// memory`). A closed section shows the plain list with no live tail.
#[tokio::test]
async fn an_updating_section_shows_its_live_tail_and_folds_to_the_count() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    let call = |id: &str, name: &str, args: &str, done: bool| {
        Entry::now(EntryKind::Tool {
            id: id.into(),
            name: name.into(),
            args: args.into(),
            result: String::new(),
            ok: true,
            done,
        })
    };
    h.app
        .push_entry(call("v", "memory_view", r#"{"id":"m1"}"#, true));
    h.app
        .push_entry(call("e", "memory_edit", r#"{"id":"m1"}"#, false));

    // Updating: the settled count then the live tail.
    let screen = h.render();
    assert!(
        screen.contains("✓ Read 1 memory · ▸ Editing a memory…"),
        "the updating summary ends with its live tail:\n{screen}"
    );
    assert!(
        !screen.contains("Updated 1 memory"),
        "a call in flight is not counted yet:\n{screen}"
    );

    // Listed: the summary header keeps the live tail; the running member's row
    // is where the spinner lives.
    let entry = h.app.active_tool_entry("v");
    h.app.active_tool_groups_mut().insert(entry);
    let screen = h.render();
    assert!(
        screen.contains("✓ Read 1 memory · ▸ Editing a memory…"),
        "the live tail stays on the listed summary header:\n{screen}"
    );
    assert!(
        screen.contains("memory_edit"),
        "the running member is listed under the summary:\n{screen}"
    );

    // Settled: the live tail is replaced by its past-tense count, in the muted
    // settled style with no accent tail left.
    h.app.transcript_mut().iter_mut().for_each(|e| {
        if let EntryKind::Tool { done, .. } = &mut e.kind {
            *done = true;
        }
    });
    let screen = h.render();
    assert!(
        screen.contains("✓ Read 1 memory · Updated 1 memory"),
        "the settled member is counted in the past tense:\n{screen}"
    );
    assert!(
        !screen.contains("▸ Editing a memory…"),
        "the live tail is gone once the member settles:\n{screen}"
    );

    // A closed, older section far above an updating one shows the plain list.
    h.app.active_tool_groups_mut().clear();
    h.app.push_entry(Entry::assistant("between"));
    h.app
        .push_entry(call("w", "memory_write", r#"{"content":"x"}"#, false));
    let screen = h.render();
    assert!(
        screen.contains("✓ Read 1 memory · Updated 1 memory"),
        "the closed section is the plain list:\n{screen}"
    );
    assert!(
        screen.contains("· ▸ Saving a memory…"),
        "the updating section below carries the live tail, not the closed one:\n{screen}"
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
    let summary = row_of("Ran 1 command · Read 1 file");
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

    // Listed: summary, one blank row (its own bottom pad), then one row per
    // call with a blank gap row between them; the summary stays on the page and
    // every row of the expanded region wears the section's own surface.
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
    let bg_at = |y: u16| buf.cell(Position::new(2, y)).unwrap().bg;
    let summary = row_of("Ran 1 command · Read 1 file");
    let shell_row = row_of("▸ ✓ shell");
    let read_row = row_of("▸ ✓ read");
    assert!(
        blank(summary + 1),
        "one blank row under the summary:\n{}",
        buffer_to_string(buf)
    );
    assert_eq!(
        shell_row,
        summary + 2,
        "the first member row starts below the summary's blank, not flush:\n{}",
        buffer_to_string(buf)
    );
    assert_eq!(
        read_row,
        shell_row + 2,
        "one blank gap row between the member rows:\n{}",
        buffer_to_string(buf)
    );
    assert_eq!(
        bg_at(summary),
        Color::Reset,
        "the summary line stays on the page:\n{}",
        buffer_to_string(buf)
    );
    let section_bg = h.app.theme.activity_bg;
    assert_ne!(
        Some(section_bg),
        h.app.theme.background,
        "the section surface is not the transcript page"
    );
    assert_ne!(section_bg, Color::Reset, "the section names a surface");
    assert_ne!(
        section_bg, h.app.theme.user_bg,
        "apart from a tool call's own block"
    );
    for (label, y) in [
        ("the first member row", shell_row),
        ("the gap row", shell_row + 1),
        ("the second member row", read_row),
        ("the trailing gap row", read_row + 1),
    ] {
        assert_eq!(
            bg_at(y),
            section_bg,
            "{label} wears the section surface:\n{}",
            buffer_to_string(buf)
        );
    }

    // Opened, the member body is a box whose top pad starts on the row
    // directly below its row, on the section's surface and not the call's own
    // block tint: the whole region stays one surface down to the gap row before
    // the next member.
    let call = h.app.active_tool_entry("a");
    h.app.open_entries.insert(call);
    h.app.invalidate_transcript_view();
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
    let bg_at = |y: u16| buf.cell(Position::new(2, y)).unwrap().bg;
    let opened = row_of("▾ ✓ shell");
    assert_eq!(
        bg_at(opened),
        section_bg,
        "the opened member's row wears the section surface:\n{}",
        buffer_to_string(buf)
    );
    assert_eq!(
        bg_at(opened + 1),
        section_bg,
        "the box surface starts on the row below the member row:\n{}",
        buffer_to_string(buf)
    );
    let result = row_of("RESULT-A");
    assert!(
        result > opened + 1,
        "the call's boxed body starts below its row:\n{}",
        buffer_to_string(buf)
    );
    let read_row = row_of("▸ ✓ read");
    for y in opened..=read_row + 1 {
        assert_eq!(
            bg_at(y),
            section_bg,
            "row {y} of the expanded region wears the section surface:\n{}",
            buffer_to_string(buf)
        );
    }
}

/// A run of tool calls groups behind one `{mark} Ran 1 command · Read 1 file`
/// summary line. Clicking the summary lists one row per call — no bodies;
/// clicking a row opens that call; clicking the summary again folds the list
/// back behind the summary.
#[tokio::test]
async fn tool_groups_collapse_behind_a_summary_and_list_on_click() {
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
        screen.contains("Ran 1 command · Read 1 file"),
        "the summary leads with the per-call sections:\n{screen}"
    );
    assert!(
        !screen.contains("RESULT-A") && !screen.contains("RESULT-B"),
        "no call bodies while collapsed:\n{screen}"
    );

    // Click the summary → listed: one row per call, still no bodies.
    let (rect, _) = h.app.tool_hits.first().copied().expect("a tool hit rect");
    click_at(&mut h.app, rect.x + 2, rect.y + 1);
    let screen = h.render();
    assert!(
        screen.contains("▸ ✓ shell: ls -la") && screen.contains("▸ ✓ read: x.rs"),
        "one row per member appears:\n{screen}"
    );
    assert!(
        !screen.contains("RESULT-A") && !screen.contains("RESULT-B"),
        "listing shows no call bodies:\n{screen}"
    );

    // Click the summary again → folded back behind it.
    click_at(&mut h.app, rect.x + 2, rect.y + 1);
    let screen = h.render();
    assert!(
        screen.contains("Ran 1 command · Read 1 file"),
        "the group folds back behind the summary:\n{screen}"
    );
    assert!(
        !screen.contains("▸ ✓ shell") && !screen.contains("RESULT-A"),
        "the rows hide again:\n{screen}"
    );
}

/// A described shell call's list row names its command; its opened body carries
/// the description header and the raw command beneath it. A click on the body
/// closes that member only, never the list, and `/verbose` still shows every
/// call's description and command. A call without a description renders its
/// command inline, and the collapsed summary is unchanged.
#[tokio::test]
async fn a_described_shell_call_lists_its_command_and_opens_its_body() {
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
        screen.contains("Ran 2 commands"),
        "the collapsed summary is unchanged:\n{screen}"
    );
    assert!(
        !screen.contains("List files") && !screen.contains("ls -la"),
        "no call rows while collapsed:\n{screen}"
    );

    // Listed: one row per call, each naming its own command.
    let head = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(head);
    let screen = h.render();
    assert!(
        screen.contains("▸ ✓ shell: ls -la") && screen.contains("▸ ✓ shell: echo plain"),
        "each call has its one-line row:\n{screen}"
    );
    assert!(
        !screen.contains("List files")
            && !screen.contains("RESULT-A")
            && !screen.contains("RESULT-B"),
        "no description or output while only listed:\n{screen}"
    );

    // Open the described call: the description labels its body's header, its
    // raw command renders beneath it and its result follows; the plain call
    // stays closed behind its row.
    let row = line_index_of(&screen, "▸ ✓ shell: ls -la").expect("the described call's row");
    click_at(&mut h.app, 2, row);
    let screen = h.render();
    assert!(
        screen.contains("✓ shell List files"),
        "the description labels the body's header:\n{screen}"
    );
    assert!(
        screen.contains("RESULT-A"),
        "the opened call's output renders:\n{screen}"
    );
    assert!(
        !screen.contains("RESULT-B"),
        "the plain call stays closed behind its row:\n{screen}"
    );

    // Clicking the open body closes that member, not the section list.
    let body = line_index_of(&screen, "List files").expect("the body's header row");
    click_at(&mut h.app, 2, body);
    let screen = h.render();
    assert!(
        h.app.active_tool_group_is_open(head),
        "clicking an open body folds the member, not the list"
    );
    assert!(
        !screen.contains("List files") && !screen.contains("RESULT-A"),
        "the member body closed:\n{screen}"
    );

    // `/verbose` shows every call's description and raw command.
    h.submit("/verbose on").await;
    let screen = h.render();
    assert!(
        screen.contains("List files") && screen.contains("ls -la"),
        "/verbose shows the described call's command:\n{screen}"
    );
    assert!(
        screen.contains("echo plain"),
        "a shell call without a description keeps its command inline:\n{screen}"
    );
}

/// Regression: a listed section's row names a described shell call by its
/// command's first line, and opening the member reveals the raw command —
/// continuation lines included — with the description header, while the
/// collapsed section summary stays compact.
#[tokio::test]
async fn a_listed_activity_section_opens_a_described_shell_calls_raw_command() {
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
        screen.contains("Ran 1 command"),
        "the collapsed summary is compact:\n{screen}"
    );
    for hidden in ["List files", "ls -la", "echo continued", "RESULT-A"] {
        assert!(
            !screen.contains(hidden),
            "{hidden} hidden while collapsed:\n{screen}"
        );
    }

    // Listed: the row names the call by its command's first line only.
    let head = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(head);
    let screen = h.render();
    assert!(
        screen.contains("▸ ✓ shell: ls -la"),
        "the row names the call by its command:\n{screen}"
    );
    assert!(
        !screen.contains("echo continued") && !screen.contains("RESULT-A"),
        "the continuation and output wait for the body:\n{screen}"
    );

    // Opened: the description header, its raw command with continuation lines,
    // and its output all show in order.
    let row = line_index_of(&screen, "▸ ✓ shell: ls -la").expect("the call's row");
    click_at(&mut h.app, 2, row);
    let screen = h.render();
    let row_of = |needle: &str| {
        line_index_of(&screen, needle)
            .unwrap_or_else(|| panic!("no row containing {needle:?}:\n{screen}"))
    };
    assert_eq!(
        screen
            .lines()
            .filter(|line| line.contains("ls -la"))
            .count(),
        2,
        "the row and the opened body's command both name the call:\n{screen}"
    );
    assert!(
        row_of("✓ shell List files") < row_of("echo continued")
            && row_of("echo continued") < row_of("RESULT-A"),
        "description, command, continuation and output in order:\n{screen}"
    );
    // The body's command line sits under the description header, before the
    // continuation line and the output.
    let command_line = screen
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains("ls -la"))
        .map(|(y, _)| y as u16)
        .nth(1)
        .expect("the body's own command line renders");
    assert!(
        row_of("✓ shell List files") < command_line && command_line < row_of("echo continued"),
        "the raw command renders below the description header, above the continuation:\n{screen}"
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
    let summaries = row_of("Ran 6 commands");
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
    // `/thinking on` shows both thoughts in full — without `/verbose`, which
    // would also show every tool call and push the summary off a 40-row
    // viewport.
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
    h.app.thinking = true;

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
        rows_with("Ran 6 commands").len(),
        1,
        "the six calls fold into one summary:\n{screen}"
    );
    assert!(
        row_of("Ran 6 commands") < row_of("thinking about it")
            && row_of("thinking about it") < row_of("✓ edit")
            && row_of("✓ edit") < replaces[0]
            && replaces[0] < replaces[1]
            && replaces[1] < row_of("thinking again")
            && row_of("thinking again") < row_of("the output"),
        "summary · thinking · edit · replace · replace · thinking · output:\n{screen}"
    );
}

/// Folding a listed section by clicking the gap row between its member rows
/// pins the section summary's top row — not the clicked gap row — so the view
/// stays on the summary while the list folds away beneath it.
///
/// Pinning to the clicked row (which sits below the summary) would slide the
/// viewport down by that gap while scrolled up.
#[tokio::test]
async fn folding_from_a_gap_click_pins_the_summary_row() {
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
    // List the section so its member rows and the gap between them render.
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
        .expect("the section summary has a clickable rect");
    let gap_row = h
        .app
        .tool_hits
        .iter()
        .find(|(_, target)| matches!(target, crate::ui::ChunkTarget::ActivityListGap(_)))
        .map(|(r, _)| r.y)
        .expect("the gap between the member rows has a clickable rect");
    assert!(
        gap_row > summary_top,
        "the clicked gap sits below the summary — the pin must not use its row"
    );

    h.app.click_transcript(1, gap_row);
    assert!(
        h.app.tool_groups.is_empty(),
        "clicking the gap between the member rows folds the list"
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

/// With the summary scrolled above the viewport, a click on a visible gap row
/// still resolves that row's own target, folds the section, and pins nothing
/// (there is no visible summary row to hold).
#[tokio::test]
async fn a_gap_click_with_a_scrolled_off_summary_folds_without_pinning() {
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
    // Open the first member's long body so the list overflows a short viewport
    // and the summary scrolls off while the gap row below the body stays on.
    h.app.open_entries.insert(head);

    let mut term = Terminal::new(TestBackend::new(60, 12)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        !h.app
            .tool_hits
            .iter()
            .any(|(_, target)| *target == crate::ui::ChunkTarget::SectionSummary(0)),
        "the summary is scrolled off the viewport"
    );
    let (gap_rect, gap_target) = h
        .app
        .tool_hits
        .iter()
        .copied()
        .find(|(_, target)| matches!(target, crate::ui::ChunkTarget::ActivityListGap(_)))
        .expect("the gap row below the open body is visible");

    click_at(&mut h.app, gap_rect.x + 2, gap_rect.y);
    assert!(
        h.app.tool_groups.is_empty(),
        "clicking the visible gap row folds the list"
    );
    assert_eq!(
        gap_target,
        crate::ui::ChunkTarget::ActivityListGap(0),
        "the visible gap row resolves by its own target"
    );
    assert_eq!(
        h.app.pending_scroll_entry, None,
        "no summary row is visible to pin to"
    );
    assert_eq!(h.app.pending_scroll_row, None);
}

/// Opening a thought member from its row pins that row — not the section
/// summary — so the row stays put while the thought's body opens under it.
#[tokio::test]
async fn opening_a_thought_member_pins_its_row_not_the_summary() {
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
    // The section head is the thought at index 0; listing it shows one row per
    // member with the thought's body shut.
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
                .contains("Ran 1 command")
        })
        .expect("the section summary is on screen");
    let (row_rect, _) = h
        .app
        .tool_hits
        .iter()
        .copied()
        .find(|(_, target)| *target == crate::ui::ChunkTarget::ActivityMember(0))
        .expect("the thought's row has its own hit target");
    assert!(
        row_rect.y > summary_row,
        "the thought's row sits below the summary"
    );

    click_at(&mut h.app, row_rect.x + 2, row_rect.y);
    assert_eq!(
        h.app.pending_scroll_entry,
        Some(crate::ui::ChunkTarget::ActivityMember(0)),
        "pinning a member targets its row, not the summary"
    );
    assert_eq!(h.app.pending_scroll_row, Some(row_rect.y));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen
            .lines()
            .any(|line| line.trim_start().starts_with("THOUGHT-BODY")),
        "the clicked thought opened in full:\n{screen}"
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
                .contains("Ran 1 command")
        })
        .expect("the section summary stays on screen");
    assert_eq!(
        after_summary_row, summary_row,
        "the summary stays put instead of jumping to the member's row:\n{screen}"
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
        screen.contains("Ran 7 commands · Read 4 files"),
        "the three runs merge into one summary:\n{screen}"
    );
    for split in ["Ran 3 commands", "Ran 2 commands", "Ran 6 commands"] {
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

/// The list keyboard cursor's hover highlight stays legible on the section's
/// own surface: the row under the cursor has its background shifted away from
/// the resting surface the other member rows wear, across the row's whole
/// width, so the cursor reads there and is not lost against the new background.
#[tokio::test]
async fn the_list_cursor_highlight_stands_out_on_the_section_surface() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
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
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);
    h.app.activity_cursor = Some(crate::app::activity_list::ActivityListCursor {
        head_idx: 0,
        head: entry,
        row: 1,
    });

    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let buf = term.backend().buffer();
    let section_bg = h.app.theme.activity_bg;
    let page = h.app.theme.background.unwrap_or(Color::Reset);
    assert_ne!(section_bg, page, "the section surface is not the page");
    let shell_row = screen_row_of(&term, "▸ ✓ shell: ls").expect("the shell row on screen");
    let read_row = screen_row_of(&term, "▸ ✓ read: x.rs").expect("the read row on screen");
    let bg_at = |x: u16, y: u16| buf.cell(Position::new(x, y)).unwrap().bg;
    assert_eq!(
        bg_at(2, read_row),
        section_bg,
        "the row off the cursor wears the section surface:\n{}",
        buffer_to_string(buf)
    );
    let rect = h
        .app
        .list_cursor_rect()
        .expect("the cursor row has a screen rect");
    assert_eq!(rect.y, shell_row, "the cursor sits on the first member row");
    let cursor_bg = bg_at(rect.x, shell_row);
    assert_ne!(
        cursor_bg,
        section_bg,
        "the cursor row's highlight shifts off the section surface:\n{}",
        buffer_to_string(buf)
    );
    assert_ne!(cursor_bg, Color::Reset, "the highlight is not the page");
    for x in rect.x..rect.x + rect.w {
        assert_eq!(
            bg_at(x, shell_row),
            cursor_bg,
            "the highlight covers the whole cursor row at column {x}:\n{}",
            buffer_to_string(buf)
        );
    }
}

/// The keyboard walks a listed section's rows once the list holds the cursor:
/// `Down` moves to the first member row, `Enter` opens that member (and a
/// second `Enter` closes it), `Space` toggles too, and `Enter` on the summary
/// row — or `Esc` anywhere on the list — folds the list back.
#[tokio::test]
async fn the_keyboard_walks_a_listed_section_and_toggles_its_rows() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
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
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);
    h.app.activity_cursor = Some(crate::app::activity_list::ActivityListCursor {
        head_idx: 0,
        head: entry,
        row: 0,
    });

    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert_eq!(
        h.app.activity_cursor.map(|cursor| cursor.row),
        Some(0),
        "the keyboard cursor starts on the summary row"
    );
    let summary_rect = h
        .app
        .list_cursor_rect()
        .expect("the cursor row has a screen rect");
    let summary_row = screen_row_of(&term, "Ran 1 command · Read 1 file").unwrap();
    assert!(
        summary_rect.y <= summary_row && summary_row < summary_rect.y + summary_rect.h,
        "the cursor highlight covers the summary row"
    );

    // Down lands on the first member row, whose highlight follows it.
    h.press(KeyCode::Down);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert_eq!(h.app.activity_cursor.map(|cursor| cursor.row), Some(1));
    let shell_row = screen_row_of(&term, "▸ ✓ shell: ls").expect("the shell row on screen");
    assert_eq!(
        h.app.list_cursor_rect().map(|rect| rect.y),
        Some(shell_row),
        "the cursor highlight sits on the first member row"
    );

    // Enter opens that member's body; the cursor stays on its row.
    h.press(KeyCode::Enter);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("RESULT-A") && !screen.contains("RESULT-B"),
        "Enter opens the member under the cursor only:\n{screen}"
    );
    assert_eq!(
        h.app.activity_cursor.map(|cursor| cursor.row),
        Some(1),
        "the cursor stays on the opened member's row"
    );

    // Down to the second member, Space opens it alongside the first.
    h.press(KeyCode::Down);
    h.press(KeyCode::Char(' '));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("RESULT-A") && screen.contains("RESULT-B"),
        "two members open at once:\n{screen}"
    );

    // Enter closes the second member again, leaving the first open.
    h.press(KeyCode::Enter);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("RESULT-A") && !screen.contains("RESULT-B"),
        "Enter closes the member under the cursor:\n{screen}"
    );
    assert!(
        h.app.active_tool_group_is_open(entry),
        "the list stays open through member toggles"
    );

    // Up to the summary row; Enter there folds the list and drops the cursor.
    h.press(KeyCode::Up);
    h.press(KeyCode::Up);
    assert_eq!(h.app.activity_cursor.map(|cursor| cursor.row), Some(0));
    h.press(KeyCode::Enter);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        h.app.tool_groups.is_empty(),
        "Enter on the summary row folds the list"
    );
    assert!(h.app.activity_cursor.is_none(), "folding drops the cursor");
    assert!(
        !screen.contains("▸ ✓ shell") && !screen.contains("RESULT-A"),
        "the list and its open body folded away:\n{screen}"
    );
}

/// `Esc` on a listed section folds it back to its summary; in vim's Normal
/// mode `j`/`k` walk the rows like the arrows, while a plain editor takes them
/// as text and drops the cursor.
#[tokio::test]
async fn esc_folds_a_listed_section_and_jk_walk_it_only_in_vim_normal_mode() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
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
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);
    // The list's rows need screen rects for the cursor to walk them.
    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    // Plain editor: `j` is text, so it drops the list cursor and lands in the
    // box instead of walking the rows.
    h.app.activity_cursor = Some(crate::app::activity_list::ActivityListCursor {
        head_idx: 0,
        head: entry,
        row: 0,
    });
    h.press(KeyCode::Char('j'));
    assert!(
        h.app.activity_cursor.is_none(),
        "a plain editor takes j as text, not as list navigation"
    );
    assert_eq!(h.app.editor.content(), "j", "the j was typed into the box");
    h.app.editor.set_content("");

    // Vim Normal mode: `j`/`k` walk the rows.
    h.app.editor = Box::new(hrdr_editor::VimEngine::with_clipboard(test_clipboard()));
    h.app.activity_cursor = Some(crate::app::activity_list::ActivityListCursor {
        head_idx: 0,
        head: entry,
        row: 0,
    });
    h.press(KeyCode::Char('j'));
    assert_eq!(
        h.app.activity_cursor.map(|cursor| cursor.row),
        Some(1),
        "j moves the cursor down to the first member row"
    );
    h.press(KeyCode::Char('j'));
    assert_eq!(h.app.activity_cursor.map(|cursor| cursor.row), Some(2));
    h.press(KeyCode::Char('k'));
    assert_eq!(
        h.app.activity_cursor.map(|cursor| cursor.row),
        Some(1),
        "k moves the cursor back up"
    );

    // Esc folds the list back to its summary and drops the cursor.
    h.press(KeyCode::Esc);
    assert!(h.app.tool_groups.is_empty(), "Esc folds the list");
    assert!(h.app.activity_cursor.is_none());
}

/// `Esc` with the list cursor on a row belongs to vim while Insert holds the
/// key: the list stays listed and drops its cursor instead of folding. Back in
/// Normal mode the same `Esc` folds the list.
#[tokio::test]
async fn esc_with_the_list_cursor_leaves_vim_insert_and_drops_the_cursor() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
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
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);

    h.app.editor = Box::new(hrdr_editor::VimEngine::with_clipboard(test_clipboard()));
    h.press(KeyCode::Char('i'));
    assert!(h.app.editor.is_insert(), "typing in vim Insert");
    h.app.activity_cursor = Some(crate::app::activity_list::ActivityListCursor {
        head_idx: 0,
        head: entry,
        row: 0,
    });
    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        h.app.list_cursor_rect().is_some(),
        "the cursor row is on screen before Esc"
    );

    // Esc leaves Insert and drops the cursor; the list stays up.
    h.press(KeyCode::Esc);
    assert_eq!(h.app.editor.mode_label(), "NORMAL", "Esc leaves vim Insert");
    assert!(
        h.app.activity_cursor.is_none(),
        "the list drops its cursor when vim takes the Esc"
    );
    assert!(
        h.app.active_tool_group_is_open(entry),
        "the list stays listed"
    );

    // No cursor left to walk: Down does not move an invisible one onto the list.
    h.press(KeyCode::Down);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        h.app.activity_cursor.is_none(),
        "Down does not walk the list after the cursor was dropped"
    );

    // With the cursor back on the list in Normal mode, Esc folds it.
    h.app.activity_cursor = Some(crate::app::activity_list::ActivityListCursor {
        head_idx: 0,
        head: entry,
        row: 0,
    });
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    h.press(KeyCode::Esc);
    assert!(
        h.app.tool_groups.is_empty(),
        "Esc in Normal mode folds the list"
    );
    assert!(h.app.activity_cursor.is_none(), "and drops the cursor");
}

/// A mid-turn double `Esc` interrupts even with the list cursor armed: the
/// first press arms the cancel and drops the cursor, the second takes the
/// interrupt — the list does not swallow either.
#[tokio::test]
async fn a_mid_turn_double_esc_with_a_list_cursor_still_interrupts() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
        result: "RESULT-A".into(),
        ok: true,
        done: true,
    }));
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);
    h.app.activity_cursor = Some(crate::app::activity_list::ActivityListCursor {
        head_idx: 0,
        head: entry,
        row: 0,
    });
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    assert!(h.app.interruptible(), "a turn is in flight");
    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();

    h.press(KeyCode::Esc);
    assert!(
        h.app.cancel_armed,
        "the first Esc arms the cancel instead of folding the list"
    );
    assert!(h.app.activity_cursor.is_none(), "and drops the list cursor");
    assert!(
        h.app.active_tool_group_is_open(entry),
        "the list stays listed"
    );

    h.press(KeyCode::Esc);
    assert!(!h.app.cancel_armed, "the second Esc takes the cancel");
    assert!(!h.app.running(), "and the turn is interrupted");
}

/// A row scrolled off the viewport loses its claim on the keyboard: the wheel
/// leaves the cursor armed but publishes no hit rect for its row, so the next
/// key — `Down` included — drops the cursor instead of walking a hidden list.
#[tokio::test]
async fn a_list_cursor_scrolled_out_of_view_stops_taking_keys() {
    use crossterm::event::{
        MouseEvent,
        MouseEventKind,
    };
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::now(EntryKind::Tool {
        id: "a".into(),
        name: "shell".into(),
        args: r#"{"command":"ls"}"#.into(),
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
    for i in 0..40 {
        h.app.push_entry(Entry::assistant(format!("filler {i}")));
    }
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);

    let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    // Park the view at the top so the listed section is on screen.
    h.app.scroll_offset = h.app.max_scroll;
    h.app.activity_cursor = Some(crate::app::activity_list::ActivityListCursor {
        head_idx: 0,
        head: entry,
        row: 0,
    });
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        h.app.list_cursor_rect().is_some(),
        "the cursor row is on screen before scrolling"
    );

    // Wheel the section off the top of the viewport.
    h.app.on_mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: 1,
        row: h.app.transcript_rect.y,
        modifiers: KeyModifiers::empty(),
    });
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        h.app.list_cursor_rect().is_none(),
        "the cursor row scrolled out of view"
    );

    h.press(KeyCode::Down);
    assert!(
        h.app.activity_cursor.is_none(),
        "Down drops the cursor rather than walking the hidden list"
    );
    assert!(
        h.app.active_tool_group_is_open(entry),
        "the list itself stays listed"
    );
}

/// Pruning that evicts a section's head closes the member bodies it held open:
/// the surviving members form a new section, and listing it must not show a
/// body the reader never opened there.
#[tokio::test]
async fn pruning_a_section_head_closes_the_member_bodies_it_held_open() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    for (id, name, args, result) in [
        ("a", "shell", r#"{"command":"ls"}"#, "RESULT-A"),
        ("b", "read", r#"{"path":"x.rs"}"#, ""),
        ("c", "shell", r#"{"command":"cat"}"#, "RESULT-C"),
    ] {
        h.app.push_entry(Entry::now(EntryKind::Tool {
            id: id.into(),
            name: name.into(),
            args: args.into(),
            result: result.into(),
            ok: true,
            done: true,
        }));
    }
    let head = h.app.active_tool_entry("a");
    let opened = h.app.active_tool_entry("c");
    h.app.active_tool_groups_mut().insert(head);
    h.app.open_entries.insert(opened);

    // Evict the section's head — the first of its three entries.
    h.app.panes.set_scrollback(2);
    h.app.prune_scrollback();
    assert_eq!(h.app.transcript().len(), 2, "only the head was evicted");
    assert!(
        !h.app.open_entries.contains(&opened),
        "the evicted section's open member went with it"
    );
    assert!(
        !h.app.active_tool_group_is_open(head),
        "and its listing key went too"
    );

    // List the surviving section: no member reads as already open.
    let new_head = h.app.active_tool_entry("b");
    h.app.active_tool_groups_mut().insert(new_head);
    assert_eq!(
        h.app.section_state(0),
        hrdr_transcript::ActivitySectionState::Listed,
        "listing the surviving section shows no member body at once"
    );
    let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        !screen.contains("RESULT-C"),
        "no member body opens uninvited:\n{screen}"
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

/// A listed activity section's trailing gap row is the region's own blank
/// separation, so the live panels below it — the loader, the todo list and the
/// sub-agent list — sit directly under it: the gap row wears the section's
/// surface, the panel keeps its own top pad, and no blank page row stacks
/// between them.
#[tokio::test]
async fn a_listed_sections_trailing_gap_row_separates_it_from_every_panel() {
    const WIDTH: u16 = 80;
    const HEIGHT: u16 = 24;

    let listed_section = |h: &mut Harness| {
        h.app
            .transcript_mut()
            .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
        let thought = Entry::now(EntryKind::Reasoning {
            text: "THOUGHT-BODY".into(),
            took_ms: Some(5_000),
        });
        let head = thought.id();
        h.app.push_entry(thought);
        h.app.active_tool_groups_mut().insert(head);
        h.app.invalidate_transcript_view();
    };
    let render = |h: &mut Harness| -> (Vec<String>, Vec<Color>) {
        let mut term = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).unwrap();
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        let buf = term.backend().buffer();
        let rows: Vec<String> = (0..HEIGHT)
            .map(|y| {
                (0..WIDTH - 1)
                    .filter_map(|x| {
                        buf.cell(Position::new(x, y))
                            .map(|c| c.symbol().to_string())
                    })
                    .collect()
            })
            .collect();
        let bgs: Vec<Color> = (0..HEIGHT)
            .map(|y| buf.cell(Position::new(2, y)).unwrap().bg)
            .collect();
        (rows, bgs)
    };
    let row_of = |rows: &[String], needle: &str| -> usize {
        rows.iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} renders:\n{}", rows.join("\n")))
    };

    // The todo panel: the gap row, the panel's own top pad, then its content.
    let mut h = Harness::new(vec![]).await;
    listed_section(&mut h);
    *h.app.todos.lock().unwrap() = vec![hrdr_agent::Todo {
        content: "SHIP IT NOW".to_string(),
        id: 7,
        status: "in_progress".to_string(),
        evidence: None,
        waits_on: None,
    }];
    let section_bg = h.app.theme.activity_bg;
    let user_bg = h.app.theme.user_bg;
    let (rows, bgs) = render(&mut h);
    let screen = rows.join("\n");
    let member_y = row_of(&rows, "THOUGHT-BODY");
    let todo_y = row_of(&rows, "SHIP IT NOW");
    assert!(
        rows[member_y + 1].trim().is_empty() && bgs[member_y + 1] == section_bg,
        "the trailing gap row is blank on the section surface:\n{screen}"
    );
    assert_eq!(
        todo_y,
        member_y + 3,
        "the todo panel sits one gap row and its own top pad below the member \
         row, with no separator stacked on the gap:\n{screen}"
    );
    assert!(
        without_bar(&rows[member_y + 2]).is_empty() && bgs[member_y + 2] == user_bg,
        "the row under the gap is the panel's own top pad, not a page \
         separator:\n{screen}"
    );

    // The loader: the same gap row, then the loader's single row.
    let mut h = Harness::new(vec![]).await;
    listed_section(&mut h);
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    let (rows, bgs) = render(&mut h);
    let screen = rows.join("\n");
    let member_y = row_of(&rows, "THOUGHT-BODY");
    assert!(
        rows[member_y + 1].trim().is_empty() && bgs[member_y + 1] == section_bg,
        "the trailing gap row is blank on the section surface:\n{screen}"
    );
    let loader_y = (member_y + 2..HEIGHT as usize)
        .find(|&y| !rows[y].trim().is_empty())
        .unwrap_or_else(|| panic!("the loader renders:\n{screen}"));
    assert_eq!(
        loader_y,
        member_y + 2,
        "the loader sits straight under the gap row:\n{screen}"
    );

    // The sub-agent panel: the gap row, the panel's own top pad, then its row.
    let mut h = Harness::new(vec![]).await;
    listed_section(&mut h);
    let sub_key = h.app.registry.next_id();
    register_subagent_with_tool(&mut h.app, sub_key, "sub-call", "ok");
    let (rows, bgs) = render(&mut h);
    let screen = rows.join("\n");
    let member_y = row_of(&rows, "THOUGHT-BODY");
    let panel_y = row_of(&rows, "· main");
    let agent_y = row_of(&rows, "subagent · sub");
    assert!(
        rows[member_y + 1].trim().is_empty() && bgs[member_y + 1] == section_bg,
        "the trailing gap row is blank on the section surface:\n{screen}"
    );
    assert_eq!(
        panel_y,
        member_y + 3,
        "the sub-agent panel sits one gap row and its own top pad below the \
         member row:\n{screen}"
    );
    assert_eq!(
        agent_y,
        panel_y + 1,
        "the delegated agent's row follows the pinned main row:\n{screen}"
    );
    assert!(
        without_bar(&rows[member_y + 2]).is_empty() && bgs[member_y + 2] == user_bg,
        "the row under the gap is the panel's own top pad, not a page \
         separator:\n{screen}"
    );
}
