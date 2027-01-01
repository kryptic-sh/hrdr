//! The live panels' bounded height and their own scroll: each panel draws at
//! most a page of rows with a header naming the rest, the wheel over a panel
//! scrolls that panel rather than the transcript, and an unscrolled panel
//! follows its active row.

use super::*;

use crate::ui::PanelId;

/// Register `count` running sub-agents labelled `agent N`, so every row of the
/// agent panel is told apart by its name on screen.
fn register_agents(h: &mut Harness, count: u64) {
    for key in 1..=count {
        let mut entry = subagent_entry(key, format!("call-{key}"), true);
        entry.label = format!("agent {key}");
        h.app.registry.register(entry);
    }
    h.app.sync_panes();
}

/// The screen rect of a panel as the last frame published it for the wheel.
fn panel_rect(h: &Harness, id: PanelId) -> crate::app::HitRect {
    h.app
        .panel_hits
        .iter()
        .find(|(_, hit)| *hit == id)
        .map(|(rect, _)| *rect)
        .unwrap_or_else(|| panic!("{id:?} published no rect: {:?}", h.app.panel_hits))
}

/// The agent ids the panel's rows publish a click for, top to bottom.
fn agent_rows(h: &App) -> Vec<hrdr_app::PaneId> {
    h.row_hits
        .iter()
        .filter_map(|(_, hit)| match hit {
            crate::ui::RowHit::Agent(id) => Some(*id),
            _ => None,
        })
        .collect()
}

/// A long agent list takes a fixed share of the screen: a page of rows and a
/// header counting the rest, whatever the list's length — while a list that
/// fits keeps every row and gets no header.
#[tokio::test]
async fn the_agent_panel_caps_its_height_and_its_header_counts_the_rest() {
    let mut h = Harness::new(vec![]).await;
    register_agents(&mut h, 8);
    let screen = h.render();

    assert!(
        screen.contains("agents 1–4 of 9"),
        "the header names the page and the whole list:\n{screen}"
    );
    for name in ["agent 1", "agent 2", "agent 3"] {
        assert!(screen.contains(name), "{name} is on the page:\n{screen}");
    }
    for name in ["agent 4", "agent 5", "agent 8"] {
        assert!(!screen.contains(name), "{name} is past the page:\n{screen}");
    }
    assert_eq!(
        agent_rows(&h.app),
        vec![
            hrdr_app::PaneId::MAIN,
            hrdr_app::PaneId(1),
            hrdr_app::PaneId(2),
            hrdr_app::PaneId(3),
        ],
        "one click target per drawn row, none for the hidden ones"
    );

    // A list that fits is the panel it always was: every row, no header.
    let mut small = Harness::new(vec![]).await;
    register_agents(&mut small, 2);
    let screen = small.render();
    assert!(
        !screen.contains("agents 1–"),
        "a short list has no header:\n{screen}"
    );
    assert_eq!(
        agent_rows(&small.app),
        vec![
            hrdr_app::PaneId::MAIN,
            hrdr_app::PaneId(1),
            hrdr_app::PaneId(2),
        ],
        "every agent is a click target"
    );
}

/// The wheel over a panel scrolls that panel's own list one row a notch, and
/// the transcript behind it stays where the reader left it.
#[tokio::test]
async fn a_wheel_over_a_panel_scrolls_it_and_leaves_the_transcript_alone() {
    let mut h = Harness::new(vec![]).await;
    register_agents(&mut h, 8);
    // The focused agent sits in the middle of the list, so the page it follows
    // is not the first one and a wheel notch has room to move either way.
    h.app.focus_pane(hrdr_app::PaneId(6));
    let screen = h.render();
    assert!(
        screen.contains("agents 4–7 of 9"),
        "the page follows the focused agent:\n{screen}"
    );
    let rect = panel_rect(&h, PanelId::Agents);
    let scroll_offset = h.app.scroll_offset;

    wheel_at(&mut h.app, true, rect.x + 2, rect.y);
    let screen = h.render();
    assert!(
        screen.contains("agents 3–6 of 9"),
        "one notch up moved the page one row:\n{screen}"
    );
    assert_eq!(
        h.app.scroll_offset, scroll_offset,
        "the transcript did not scroll"
    );

    wheel_at(&mut h.app, false, rect.x + 2, rect.y);
    wheel_at(&mut h.app, false, rect.x + 2, rect.y);
    let screen = h.render();
    assert!(
        screen.contains("agents 5–8 of 9"),
        "two notches down moved it back and past:\n{screen}"
    );
    assert_eq!(
        h.app.panel_scroll[PanelId::Agents.index()].offset,
        Some(4),
        "the panel remembers where the reader scrolled it"
    );

    // Scrolling never leaves the list: the first row of the page is the first of
    // the body, and the last page shows the final row.
    for _ in 0..20 {
        wheel_at(&mut h.app, true, rect.x + 2, rect.y);
    }
    let screen = h.render();
    assert!(screen.contains("agents 1–4 of 9"), "{screen}");
    for _ in 0..20 {
        wheel_at(&mut h.app, false, rect.x + 2, rect.y);
    }
    let screen = h.render();
    assert!(screen.contains("agents 6–9 of 9"), "{screen}");
    assert!(screen.contains("agent 8"), "{screen}");
}

/// A panel the reader never scrolled keeps following its active row across
/// redraws: each frame writes its scroll state back, and that must not turn the
/// followed window into an offset — following would then last exactly one draw
/// and the next focus switch or new command would leave the active row off
/// screen. Once the reader wheels the panel, a later change leaves it where they
/// put it.
#[tokio::test]
async fn an_unscrolled_panel_keeps_following_across_redraws() {
    let mut h = Harness::new(vec![]).await;
    register_agents(&mut h, 8);

    // One capped frame while following: the panel writes its scroll state back.
    let screen = h.render();
    assert!(screen.contains("agents 1–4 of 9"), "{screen}");
    assert_eq!(
        h.app.panel_scroll[PanelId::Agents.index()].offset,
        None,
        "following is not a scroll offset"
    );

    h.app.focus_pane(hrdr_app::PaneId(6));
    let screen = h.render();
    assert!(
        screen.contains("agents 4–7 of 9"),
        "the page moved to the newly focused agent:\n{screen}"
    );
    assert!(
        screen.contains("agent 6"),
        "the focused agent is on screen:\n{screen}"
    );

    h.app.focus_pane(hrdr_app::PaneId(2));
    let screen = h.render();
    assert!(
        screen.contains("agents 1–4 of 9"),
        "following still works on the third draw:\n{screen}"
    );

    // A background command panel follows the newest command the same way.
    for id in 1..=7 {
        push_background_command(&mut h, id, &format!("shell: job {id}"), "");
    }
    let screen = h.render();
    assert!(
        screen.contains("background 4–7 of 7"),
        "the newest command is followed:\n{screen}"
    );
    push_background_command(&mut h, 8, "shell: job 8", "");
    let screen = h.render();
    assert!(
        screen.contains("background 5–8 of 8"),
        "a new command moved the page:\n{screen}"
    );

    // One notch of the reader's own, and the panel stays where they put it.
    let rect = panel_rect(&h, PanelId::Background);
    wheel_at(&mut h.app, true, rect.x + 2, rect.y);
    push_background_command(&mut h, 9, "shell: job 9", "");
    let screen = h.render();
    assert!(
        screen.contains("background 4–7 of 9"),
        "the reader's scroll survived the new command:\n{screen}"
    );
    assert!(
        !screen.contains("shell: job 9"),
        "and the newest command is not chased:\n{screen}"
    );
}

/// A click on a scrolled panel row switches to the agent drawn on that row —
/// the hits follow the rows the window drew, header included.
#[tokio::test]
async fn a_click_on_a_scrolled_panel_row_switches_to_the_agent_on_it() {
    let mut h = Harness::new(vec![]).await;
    register_agents(&mut h, 8);
    h.app.focus_pane(hrdr_app::PaneId(6));
    h.render();
    let rect = panel_rect(&h, PanelId::Agents);
    // One notch up from the page that follows the focused agent, so the page
    // starts at an agent other than main — the click proves a switch.
    wheel_at(&mut h.app, true, rect.x + 2, rect.y);
    let screen = h.render();

    // The first clickable row of the panel is the first row of the page.
    let (rect, hit) = h
        .app
        .row_hits
        .iter()
        .find(|(_, hit)| matches!(hit, crate::ui::RowHit::Agent(_)))
        .cloned()
        .expect("a drawn row is a click target");
    let crate::ui::RowHit::Agent(id) = hit else {
        unreachable!("filtered for an agent row");
    };
    let row_text = screen
        .lines()
        .nth(rect.y as usize)
        .unwrap_or_else(|| panic!("row {} is off screen:\n{screen}", rect.y));
    assert!(
        row_text.contains(&format!("agent {}", id.0)),
        "the row at {} names agent {}: {row_text:?}",
        rect.y,
        id.0
    );
    assert!(
        screen.contains("agents 3–6 of 9"),
        "the panel is scrolled one row off its following page:\n{screen}"
    );

    click_at(&mut h.app, rect.x + 2, rect.y);
    assert_eq!(
        h.app.panes.active(),
        id,
        "the click switched to the agent on that row"
    );
}

/// Both layouts cap the panel at its page: the comfy style keeps its pad rows
/// around it and the compact style draws the page flush, and neither grows the
/// panel past the cap however long the list is.
#[tokio::test]
async fn both_layouts_cap_the_panel_at_its_page() {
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
        register_agents(&mut h, 8);
        let screen = h.render();
        assert!(
            screen.contains("agents 1–4 of 9"),
            "{style}: the capped page is drawn:\n{screen}"
        );
        let rect = panel_rect(&h, PanelId::Agents);
        // Five body rows — the header and the four below it — plus the style's
        // own pad rows: two in the comfy style, none in the compact one.
        let pads = match &h.app.layout {
            hrdr_app::LayoutStyle::Compact => 0,
            _ => 2,
        };
        assert_eq!(
            rect.h,
            5 + pads,
            "{style}: the panel takes its own rows and no more: {rect:?}"
        );
    }
}

/// A long todo list keeps the task being worked on on screen: the item in
/// progress sorts to the top, so the panel opens on the page that holds it and
/// names the rest in its header.
#[tokio::test]
async fn a_long_todo_list_keeps_the_task_in_progress_on_screen() {
    let mut h = Harness::new(vec![]).await;
    let todos: Vec<hrdr_agent::Todo> = (1..=8)
        .map(|id| hrdr_agent::Todo {
            content: format!("task {id}"),
            id,
            status: match id {
                8 => "in_progress".to_string(),
                _ => "pending".to_string(),
            },
            evidence: None,
            waits_on: None,
        })
        .collect();
    *h.app.todos.lock().unwrap() = todos;
    let screen = h.render();

    assert!(
        screen.contains("todo 1–4 of 6"),
        "the page holds the in-progress task:\n{screen}"
    );
    assert!(
        screen.contains("#8 task 8"),
        "the task being worked on is on it:\n{screen}"
    );
    // The window is the first page, not the last: the item being worked on sorts
    // to the top, and following it never leaves it above the window.
    assert!(!screen.contains("task 4"), "{screen}");
}
