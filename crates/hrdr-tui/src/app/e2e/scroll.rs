//! Scroll offset and hit rects: preserved while scrolled up, clamped, and never
//! left stale.

use super::*;

// ---------------------------------------------------------------------------
// Scroll-offset preservation (Task 27 regression guard)
// ---------------------------------------------------------------------------

/// `TurnMsg::System` (async out-of-band line, e.g. a late `/models` result)
/// must NOT reset `scroll_offset` when the user has scrolled up.  When already
/// following (offset == 0) the value must remain 0 (still following).
#[tokio::test]
async fn system_msg_preserves_scroll_when_scrolled_up() {
    let mut h = Harness::new(vec![]).await;

    // Simulate the user having scrolled up.
    h.app.scroll_offset = 10;
    h.app
        .on_turn_msg(TurnMsg::System("async /models result".to_string()));
    assert_eq!(
        h.app.scroll_offset, 10,
        "TurnMsg::System reset scroll_offset while user was scrolled up"
    );

    // While following (offset == 0) the value must stay 0.
    h.app.scroll_offset = 0;
    h.app
        .on_turn_msg(TurnMsg::System("another notice".to_string()));
    assert_eq!(
        h.app.scroll_offset, 0,
        "TurnMsg::System changed scroll_offset while user was following"
    );
}

/// `TurnMsg::Diff` (async diff block from `/diff`) must not yank the scroll
/// position when the user is scrolled up.
#[tokio::test]
async fn diff_msg_preserves_scroll_when_scrolled_up() {
    let mut h = Harness::new(vec![]).await;

    h.app.scroll_offset = 5;
    h.app.on_turn_msg(TurnMsg::Diff(
        "--- a\n+++ b\n@@ -1 +1 @@\n-old\n+new".to_string(),
    ));
    assert_eq!(
        h.app.scroll_offset, 5,
        "TurnMsg::Diff reset scroll_offset while user was scrolled up"
    );

    h.app.scroll_offset = 0;
    h.app.on_turn_msg(TurnMsg::Diff(
        "--- a\n+++ b\n@@ -1 +1 @@\n-old\n+new".to_string(),
    ));
    assert_eq!(
        h.app.scroll_offset, 0,
        "TurnMsg::Diff changed scroll_offset while user was following"
    );
}

/// `AgentEvent::Notice` (MCP warning, health alert, step-budget exhaustion,
/// etc.) must not reset the scroll position when the user is scrolled up.
#[tokio::test]
async fn notice_event_preserves_scroll_when_scrolled_up() {
    use hrdr_agent::AgentEvent;

    let mut h = Harness::new(vec![]).await;

    h.app.scroll_offset = 7;
    h.inject(AgentEvent::Notice("tool-round limit reached".to_string()));
    assert_eq!(
        h.app.scroll_offset, 7,
        "AgentEvent::Notice reset scroll_offset while user was scrolled up"
    );

    h.app.scroll_offset = 0;
    h.inject(AgentEvent::Notice("health warning".to_string()));
    assert_eq!(
        h.app.scroll_offset, 0,
        "AgentEvent::Notice changed scroll_offset while user was following"
    );
}

// ---------------------------------------------------------------------------
// Transcript scroll clamp (render-driven)
// ---------------------------------------------------------------------------

/// After a render pass, `scroll_offset` must be clamped to `max_scroll` (the
/// actual content height minus the viewport height).  Setting an absurdly large
/// offset and then rendering must bring it back in range.
#[tokio::test]
async fn scroll_offset_clamped_to_max_scroll_after_render() {
    let mut h = Harness::new(vec![MockReply::Text("hello world".to_string())]).await;
    h.submit("hi").await;
    // An unreachably large scroll offset.
    h.app.scroll_offset = usize::MAX / 2;
    h.render(); // drives draw(), which clamps scroll_offset to max_scroll
    assert!(
        h.app.scroll_offset <= h.app.max_scroll,
        "scroll_offset {} exceeds max_scroll {} after render",
        h.app.scroll_offset,
        h.app.max_scroll
    );
}

/// Scrolled up, new content streaming in must not move the viewport: the view
/// stays on the same content rows. The `scroll_offset` compensation in
/// `draw_chunks` adds however many rows `max_scroll` grew so the from-top
/// position is preserved.
///
/// A new tool call that merges into a collapsed group below the marker changes
/// nothing — the folded summary's height is the same whether it holds one call
/// or three — so the marker must not budge.
#[tokio::test]
async fn a_merged_tool_call_keeps_the_scrolled_up_viewport() {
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
    h.app.push_entry(Entry::assistant("PIN-MARKER"));
    h.app.push_entry(tool("a", "shell"));
    h.app.push_entry(tool("b", "read"));
    for i in 0..12 {
        h.app.push_entry(Entry::assistant(format!("filler {i}")));
    }

    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        h.app.max_scroll > 0,
        "the transcript overflows the viewport"
    );

    // Scroll to the top: the marker is on screen, the group right below it.
    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let before = screen_row_of(&term, "PIN-MARKER").expect("marker on screen");
    assert!(h.app.scroll_offset > 0, "scrolled up");

    // A new tool call merges into the collapsed group below the marker.
    h.app.push_entry(tool("c", "shell"));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let after = screen_row_of(&term, "PIN-MARKER").expect("marker still on screen");
    assert_eq!(
        after,
        before,
        "the viewport moved:\n{}",
        buffer_to_string(term.backend().buffer())
    );
}

/// The same pin holds when the group is expanded and the merged call GROWS it:
/// the growth sits between the marker and the filler, and the compensation
/// must keep the marker on the same screen row.
#[tokio::test]
async fn an_expanded_group_growing_keeps_the_scrolled_up_viewport() {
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
    h.app.push_entry(Entry::assistant("PIN-MARKER"));
    h.app.push_entry(tool("a", "shell"));
    h.app.push_entry(tool("b", "read"));
    let entry = h.app.active_tool_entry("a");
    h.app.active_tool_groups_mut().insert(entry);
    for i in 0..12 {
        h.app.push_entry(Entry::assistant(format!("filler {i}")));
    }

    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        h.app.max_scroll > 0,
        "the transcript overflows the viewport"
    );

    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let before = screen_row_of(&term, "PIN-MARKER").expect("marker on screen");
    assert!(h.app.scroll_offset > 0, "scrolled up");

    // A new tool call merges into the expanded group: it grows in place.
    h.app.push_entry(tool("c", "shell"));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let after = screen_row_of(&term, "PIN-MARKER").expect("marker still on screen");
    assert_eq!(
        after,
        before,
        "the viewport moved:\n{}",
        buffer_to_string(term.backend().buffer())
    );
}

/// The same pin holds when a whole NEW group opens below the view (after an
/// `edit`/`replace` boundary): content appended at the bottom grows
/// `max_scroll`, and the compensation keeps the marker put.
#[tokio::test]
async fn a_new_group_streaming_in_keeps_the_scrolled_up_viewport() {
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
    h.app.push_entry(Entry::assistant("PIN-MARKER"));
    h.app.push_entry(tool("a", "shell"));
    h.app.push_entry(tool("e1", "edit"));
    for i in 0..12 {
        h.app.push_entry(Entry::assistant(format!("filler {i}")));
    }

    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        h.app.max_scroll > 0,
        "the transcript overflows the viewport"
    );

    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let before = screen_row_of(&term, "PIN-MARKER").expect("marker on screen");
    assert!(h.app.scroll_offset > 0, "scrolled up");

    // A new tool call lands after the edit boundary: a brand-new group opens
    // at the bottom of the transcript.
    h.app.push_entry(tool("c", "shell"));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let after = screen_row_of(&term, "PIN-MARKER").expect("marker still on screen");
    assert_eq!(
        after,
        before,
        "the viewport moved:\n{}",
        buffer_to_string(term.backend().buffer())
    );
}

/// The real event stream, not just direct pushes: a turn that calls a tool
/// emits `ToolStart` → `ToolEnd` → `Usage` → `TurnDone` → `Done`, each applied
/// to the app and drawn, exactly as the event loop does. Scrolled up the whole
/// way, the viewport must not move at any step — the tool folds into its
/// summary (constant height) and the closing stats line lands at the bottom.
#[tokio::test]
async fn a_real_tool_round_keeps_the_scrolled_up_viewport() {
    let mut h = Harness::new(vec![
        MockReply::ToolCalls(vec![(
            "shell".to_string(),
            r#"{"command":"echo hi"}"#.to_string(),
        )]),
        MockReply::Text("done".to_string()),
    ])
    .await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::assistant("PIN-MARKER"));
    for i in 0..12 {
        h.app.push_entry(Entry::assistant(format!("filler {i}")));
    }

    let mut term = Terminal::new(TestBackend::new(60, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        h.app.max_scroll > 0,
        "the transcript overflows the viewport"
    );
    h.app.scroll_offset = h.app.max_scroll;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let before = screen_row_of(&term, "PIN-MARKER").expect("marker on screen");
    assert!(h.app.scroll_offset > 0, "scrolled up");

    // Launch the turn without draining the channel — the test drives it.
    h.type_str("go");
    h.press(KeyCode::Enter);
    let mut saw_tool = false;
    let mut saw_done = false;
    while !saw_done {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(10), h.rx.recv())
            .await
            .expect("a turn event")
            .expect("channel stays open");
        saw_tool |= Harness::is_tool_round_event(&msg);
        saw_done = matches!(msg, TurnMsg::Done(_));
        h.app.on_turn_msg(msg);
        term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
        if let Some(row) = screen_row_of(&term, "PIN-MARKER") {
            assert_eq!(
                row,
                before,
                "the viewport moved:\n{}",
                buffer_to_string(term.backend().buffer())
            );
        }
    }
    assert!(saw_tool, "the turn actually called a tool");
    assert!(!h.app.running(), "the turn finished after Done");
}

/// An opened thought survives scrollback pruning under its stable identity —
/// not folded, and not leaving stale view state that a later Reasoning entry
/// would inherit uninvited. (The 2026-08-06 correctness finding: `thinking_open`
/// was keyed by transcript index while `prune_scrollback` shifted every index.)
#[tokio::test]
async fn opened_thought_survives_scrollback_pruning() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    // A thought opened mid-transcript, at index 400 (the finding's repro).
    for i in 0..400 {
        h.app.push_entry(Entry::assistant(format!("filler {i}")));
    }
    h.app.push_entry(Entry::reasoning("the opened thought"));
    let opened_id = h.app.transcript()[400].id();
    h.app.open_entries.insert(opened_id);
    // Grow past the 500-entry scrollback cap: each push past it evicts the
    // oldest entry, so 8 evictions land and every surviving index shifts down.
    for i in 0..107 {
        h.app.push_entry(Entry::assistant(format!("tail {i}")));
    }
    assert!(
        matches!(h.app.transcript()[392].kind, EntryKind::Reasoning { .. }),
        "the thought survived the pruning at its new index"
    );
    assert!(
        h.app.open_entries.contains(&opened_id),
        "the opened thought stays open: {:?}",
        h.app.open_entries
    );
    assert_eq!(
        h.app.open_entries.len(),
        1,
        "no stale index left behind to open a different entry"
    );
}

/// Pruning the main transcript must not discard expansion state owned by a
/// different pane.
#[tokio::test]
async fn main_scrollback_pruning_preserves_an_open_subagent_thought() {
    let mut h = Harness::new(vec![]).await;
    let sub = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: 1,
        bg_id: None,
        tool_id: Some("call-1".to_string()),
        label: "reviewer".to_string(),
        profile: None,
        model: "model".to_string(),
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
    h.app.registry.record(
        1,
        hrdr_agent::AgentEvent::Reasoning("sub-agent thought body".to_string()),
    );
    h.app.registry.record(1, &hrdr_agent::AgentEvent::TurnDone);
    h.app.sync_panes();
    let thought_id = h.app.panes.pane_for(1).unwrap().transcript()[0].id();
    h.app.open_entries.insert(thought_id);
    // List the sub-agent's section too, so the opened thought's body shows
    // under its row when the pane is focused.
    h.app
        .tool_groups
        .entry(hrdr_app::PaneId(1))
        .or_default()
        .insert(thought_id);

    for i in 0..=h.app.panes.scrollback() {
        h.app
            .push_entry(Entry::assistant(format!("main filler {i}")));
    }

    assert!(
        h.app.open_entries.contains(&thought_id),
        "main pruning must not alter another pane's expansion state"
    );
    h.app.focus_pane(hrdr_app::PaneId(1));
    let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
    term.draw(|frame| ui::draw(frame, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("sub-agent thought body"),
        "the opened thought remains expanded after main pruning:\n{screen}"
    );
}

fn long_tool_entry(id: &str) -> Entry {
    let long = (1..=12)
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    Entry::now(EntryKind::Tool {
        id: id.into(),
        name: "shell".into(),
        args: "{}".into(),
        result: long,
        ok: true,
        done: true,
    })
}

/// Clicking a stale out-of-bounds `tool_hits` entry or a shifted non-tool entry
/// must be ignored without panicking or leaving a pending scroll pin.
#[tokio::test]
async fn stale_out_of_bounds_hits_are_ignored_without_pinning_scroll() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::assistant("only entry"));
    h.render();
    let area = h.app.transcript_rect;
    let col = area.x;
    let row = area.y;
    let hit_rect = super::super::HitRect {
        x: area.x,
        y: row,
        w: area.w.max(10),
        h: 1,
    };

    h.app.tool_hits = vec![(
        hit_rect,
        crate::ui::ChunkTarget::Entry(h.app.transcript().len() + 1),
    )];
    h.app.row_hits.clear();
    h.app.pending_scroll_entry = None;
    h.app.pending_scroll_row = None;
    click_at(&mut h.app, col, row);
    assert_eq!(h.app.pending_scroll_entry, None);
    assert_eq!(h.app.pending_scroll_row, None);
    assert!(h.app.tool_groups.is_empty());
    assert!(h.app.open_entries.is_empty());

    // Shifted index landing in-bounds on plain assistant text must not pin scroll either.
    h.app.row_hits.clear();
    h.app.tool_hits = vec![(hit_rect, crate::ui::ChunkTarget::Entry(0))];
    click_at(&mut h.app, col, row);
    assert_eq!(h.app.pending_scroll_entry, None);
    assert_eq!(h.app.pending_scroll_row, None);
}

/// Evicting entries from the main transcript invalidates prior hit coordinates
/// when main is active, while leaving an active sub-agent pane's hits intact.
#[tokio::test]
async fn prune_scrollback_clears_hits_only_when_main_is_active() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(Entry::assistant("oldest"));
    h.app.push_entry(long_tool_entry("first"));
    h.app.push_entry(long_tool_entry("second"));
    let first_id = h.app.active_tool_entry("first");
    h.app.active_tool_groups_mut().insert(first_id);
    h.render_h(50);

    let (summary_rect, _) = h.app.tool_hits.first().copied().expect("summary hit");
    let (call_rect, _) = h
        .app
        .tool_hits
        .iter()
        .find(|(_, target)| *target == crate::ui::ChunkTarget::ActivityMember(2))
        .copied()
        .expect("member row hit");
    let click_col = h.app.transcript_rect.x;

    // Force `"oldest"` out so surviving indices shift down.
    h.app.panes.set_scrollback(3);
    h.app.push_entry(Entry::assistant("newest"));
    assert!(h.app.tool_hits.is_empty());
    assert!(h.app.row_hits.is_empty());

    click_at(&mut h.app, click_col, call_rect.y);
    assert!(h.app.active_tool_group_is_open(first_id));
    click_at(&mut h.app, click_col, summary_rect.y);
    assert!(h.app.active_tool_group_is_open(first_id));
    assert_eq!(h.app.pending_scroll_entry, None);

    // Pruning main while a sub-agent pane is active must preserve the sub-agent's hits.
    let sub_key = h.app.registry.next_id();
    register_subagent_with_tool(&mut h.app, sub_key, "sub-call", "ok");
    h.app.focus_pane(hrdr_app::PaneId(sub_key));
    h.render_h(50);
    let sub_hits: Vec<_> = h
        .app
        .tool_hits
        .iter()
        .map(|(r, idx)| ((r.x, r.y, r.w, r.h), *idx))
        .collect();
    assert!(!sub_hits.is_empty());

    h.app.panes.set_scrollback(1);
    h.app.push_entry(Entry::assistant("main overflow"));
    let after_hits: Vec<_> = h
        .app
        .tool_hits
        .iter()
        .map(|(r, idx)| ((r.x, r.y, r.w, r.h), *idx))
        .collect();
    assert_eq!(after_hits, sub_hits);
}

/// Clearing the main transcript drops hit maps and any pending scroll pin.
#[tokio::test]
async fn clear_transcript_clears_stale_hits_before_next_draw() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(long_tool_entry("first"));
    let first_id = h.app.active_tool_entry("first");
    h.app.active_tool_groups_mut().insert(first_id);
    h.render_h(50);

    let (summary_rect, _) = h.app.tool_hits.first().copied().expect("summary hit");
    let (call_rect, _) = h.app.tool_hits.last().copied().expect("call hit");
    let click_col = h.app.transcript_rect.x;
    click_at(&mut h.app, click_col, call_rect.y);
    assert!(h.app.pending_scroll_entry.is_some());
    assert!(h.app.pending_scroll_row.is_some());

    h.app.clear_transcript();
    assert!(h.app.tool_hits.is_empty());
    assert!(h.app.row_hits.is_empty());
    assert_eq!(h.app.pending_scroll_entry, None);
    assert_eq!(h.app.pending_scroll_row, None);

    click_at(&mut h.app, click_col, summary_rect.y);
    assert_eq!(h.app.pending_scroll_entry, None);
}

/// Switching panes clears hit maps so a click before the next draw cannot hit
/// an unrelated entry in the newly focused pane.
#[tokio::test]
async fn focus_pane_clears_stale_hits_before_next_draw() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(long_tool_entry("main-call"));
    let sub_key = h.app.registry.next_id();
    register_subagent_with_tool(&mut h.app, sub_key, "sub-call", "sub-out");

    h.render_h(50);
    let (summary_rect, _) = h.app.tool_hits.first().copied().expect("main summary hit");
    let click_col = h.app.transcript_rect.x;
    assert!(!h.app.row_hits.is_empty(), "switcher populates row_hits");

    h.app.focus_pane(hrdr_app::PaneId(sub_key));
    assert!(h.app.tool_hits.is_empty());
    assert!(h.app.row_hits.is_empty());

    let sub_tool_id = h.app.active_tool_entry("sub-call");
    click_at(&mut h.app, click_col, summary_rect.y);
    assert!(!h.app.active_tool_group_is_open(sub_tool_id));
    assert_eq!(h.app.pending_scroll_entry, None);

    h.render_h(50);
    assert!(!h.app.tool_hits.is_empty());
    h.app.focus_pane(hrdr_app::PaneId::MAIN);
    assert!(h.app.tool_hits.is_empty());
    assert!(h.app.row_hits.is_empty());
}

/// Replacing the session via `apply_session` clears hit maps before the next draw.
#[tokio::test]
async fn apply_session_clears_stale_hits_before_next_draw() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(long_tool_entry("old-a"));
    h.app.push_entry(long_tool_entry("old-b"));
    let old_head = h.app.active_tool_entry("old-a");
    h.app.active_tool_groups_mut().insert(old_head);
    h.render_h(50);

    let (summary_rect, _) = h.app.tool_hits.first().copied().expect("summary hit");
    let click_col = h.app.transcript_rect.x;
    assert!(h.app.tool_hits.len() >= 2);

    let mut next_state = hrdr_app::SessionState {
        model: "local://test-model".parse().unwrap(),
        cwd: h.app.tools_cwd().display().to_string(),
        ..Default::default()
    };
    next_state.transcript.push(long_tool_entry("new-a"));
    let new_head = next_state.transcript[0].id();

    h.app
        .apply_session("resumed".to_string(), hrdr_app::Session::new(next_state));
    assert!(h.app.tool_hits.is_empty());
    assert!(h.app.row_hits.is_empty());

    click_at(&mut h.app, click_col, summary_rect.y);
    assert!(!h.app.active_tool_group_is_open(new_head));
    assert_eq!(h.app.pending_scroll_entry, None);
}

/// Dropping the active sub-agent pane during `sync_panes` falls back to main
/// and clears stale hits from the vanished pane.
#[tokio::test]
async fn sync_panes_clears_stale_hits_when_active_pane_falls_back_to_main() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .transcript_mut()
        .retain(|e| !matches!(e.kind, EntryKind::Notice(_) | EntryKind::Header));
    h.app.push_entry(long_tool_entry("main-call"));
    let main_tool_id = h.app.active_tool_entry("main-call");

    let sub_key = h.app.registry.next_id();
    register_subagent_with_tool(&mut h.app, sub_key, "sub-call", "sub-out");
    h.app.focus_pane(hrdr_app::PaneId(sub_key));
    h.render_h(50);

    let (summary_rect, _) = h.app.tool_hits.first().copied().expect("sub summary hit");
    let click_col = h.app.transcript_rect.x;
    assert!(!h.app.row_hits.is_empty());

    h.app.registry.with(|v| v.retain(|e| e.key != sub_key));
    h.app.sync_panes();
    assert_eq!(h.app.panes.active(), hrdr_app::PaneId::MAIN);
    assert!(h.app.tool_hits.is_empty());
    assert!(h.app.row_hits.is_empty());

    click_at(&mut h.app, click_col, summary_rect.y);
    assert!(!h.app.active_tool_group_is_open(main_tool_id));
    assert_eq!(h.app.pending_scroll_entry, None);
}
