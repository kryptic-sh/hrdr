//! Sub-agent panes: switching, steering, restoring and releasing them.

use super::*;

/// Your place in a conversation, and the message you were half-way through typing
/// to it, belong to *that* conversation. Glancing at the main agent and coming
/// back must leave both exactly as they were.
#[tokio::test]
async fn switching_agents_keeps_each_ones_place_and_draft() {
    let mut h = Harness::new(vec![]).await;
    let sub = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: 1,
        bg_id: None,
        tool_id: Some("call-1".to_string()),
        label: "explorer".to_string(),
        profile: None,
        model: "haiku".to_string(),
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
        chatgpt_plan: false,
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: Some(hrdr_agent::AgentHandle::new(sub)),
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
    });
    h.app.sync_panes();

    // Half-write a message to main, and scroll back through its transcript.
    h.type_str("a thought for main");
    h.app.scroll_offset = 12;

    // Go to the sub-agent: a different conversation, so a clean box and its own
    // place — not main's leftovers.
    h.app.focus_pane(hrdr_app::PaneId(1));
    assert_eq!(
        h.app.editor.content(),
        "",
        "the sub-agent's box starts empty"
    );
    assert_eq!(h.app.scroll_offset, 0);

    // Half-write something to the sub-agent, and scroll its transcript.
    h.type_str("wait, check auth");
    h.app.scroll_offset = 5;

    // Back to main: its draft and its place are exactly where we left them.
    h.app.focus_pane(hrdr_app::PaneId::MAIN);
    assert_eq!(h.app.editor.content(), "a thought for main");
    assert_eq!(h.app.scroll_offset, 12, "main's place is kept");

    // And back to the sub-agent: so are its.
    h.app.focus_pane(hrdr_app::PaneId(1));
    assert_eq!(
        h.app.editor.content(),
        "wait, check auth",
        "what you were typing to a sub-agent survives a glance at main"
    );
    assert_eq!(h.app.scroll_offset, 5, "and so does your place in it");
}

/// The input box talks to whichever agent is on screen. On a sub-agent's pane a
/// message steers *that* sub-agent — it goes into the very queue its `run` is
/// draining — and is shown in its transcript. The main agent's conversation is not
/// touched: a side-conversation stays on the side.
#[tokio::test]
async fn the_input_box_routes_to_the_focused_agent() {
    let mut h = Harness::new(vec![]).await;

    let sub = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    let mailbox = hrdr_agent::Mailbox::new();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: 1,
        bg_id: Some(1),
        tool_id: Some("call-1".to_string()),
        label: "explorer".to_string(),
        profile: None,
        model: "haiku".to_string(),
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
        chatgpt_plan: false,
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: Some(hrdr_agent::AgentHandle::new(sub)),
        mailbox: mailbox.clone(),
        // Mid-turn: a message must be delivered as steering, not a new turn.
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
    });
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(1));

    let main_before = h.app.transcript().len();
    h.submit("check the auth module too").await;

    // It reached the sub-agent's steering queue — the one its `run` drains.
    let steered: Vec<String> = mailbox
        .snapshot()
        .iter()
        .map(|envelope| envelope.body.display.clone())
        .collect();
    assert_eq!(
        steered,
        vec!["check the auth module too".to_string()],
        "the message steers the agent being viewed"
    );

    // It shows in that agent's transcript when the agent *takes* it — the same rule
    // the main agent follows (`AgentEvent::Steered` is emitted as the message enters
    // the conversation, so the transcript's order matches the model's view). Here
    // that is the agent's own record; replay it as `run` would on its next round.
    h.app.registry.record(
        1,
        hrdr_agent::AgentEvent::Steered("check the auth module too".to_string()),
    );
    h.app.sync_panes();
    let sub_pane = h
        .app
        .panes
        .subs()
        .iter()
        .find(|p| p.id == hrdr_app::PaneId(1))
        .unwrap();
    assert!(
        sub_pane
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t == "check the auth module too")),
        "the sub-agent's transcript records what you said to it"
    );

    // …and nowhere near the main conversation.
    assert_eq!(
        h.app.transcript().len(),
        main_before,
        "a side-conversation does not enter the main agent's transcript"
    );
    assert!(!h.app.running(), "and it did not start a main-agent turn");
}

/// The agent list switches the view. It lists **main first** (so there is always a
/// way back) and then each live sub-agent; clicking a row makes that agent the one
/// on screen. The sub-agent's transcript is self-contained: it renders only while
/// that agent is active, and never bleeds into the parent's `task` block, which
/// records *what was delegated* rather than replaying the work.
#[tokio::test]
async fn the_agent_list_switches_the_focused_agent() {
    let mut h = Harness::new(vec![]).await;
    h.app.state_mut().name = "my session".to_string();

    // With nothing delegated there is only the main agent, so no list at all.
    assert!(
        !h.app.panes.show_switcher(),
        "a fresh session shows no list"
    );

    // Delegate: the parent's `agent` block, and a live sub-agent behind it.
    h.app
        .push_entry(Entry::tool_running("call-1", "agent", "{}"));
    let sub = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: 1,
        bg_id: None,
        tool_id: Some("call-1".to_string()),
        label: "explorer".to_string(),
        profile: None,
        model: "haiku".to_string(),
        provider: Some("claude".to_string()),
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
        chatgpt_plan: false,
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: Some(hrdr_agent::AgentHandle::new(sub)),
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
    });

    // Its output arrives as ToolOutput on the `task` call that spawned it.
    // The sub-agent works. It records what it emits on its own entry — that record
    // is what its pane is built from, so it does not matter whether anyone was
    // watching (or even whether the pane existed) while it ran.
    h.app.registry.record(
        1,
        hrdr_agent::AgentEvent::Text("reading the codebase".to_string()),
    );
    // The parent also sees the blocking call's flattened output. It must be
    // dropped, not folded in twice.
    h.app.apply_event(hrdr_agent::AgentEvent::ToolOutput {
        id: "call-1".to_string(),
        chunk: "reading the codebase".to_string(),
    });

    let mut term = Terminal::new(TestBackend::new(70, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    let row_of = |screen: &str, needle: &str| -> Option<u16> {
        screen
            .lines()
            .position(|l| l.contains(needle))
            .map(|y| y as u16)
    };

    // The list appeared, main first, and the sub-agent is on it.
    assert!(h.app.panes.show_switcher(), "delegating brings the list up");
    let main_y = row_of(&screen, "· main").expect("main is listed");
    let sub_y = row_of(&screen, "explorer").expect("the sub-agent is listed");
    assert!(
        main_y < sub_y,
        "main is first — it is the way back:\n{screen}"
    );

    // We are still on main, and the sub-agent's work is NOT in its transcript.
    assert!(h.app.panes.active().is_main());
    assert!(
        !screen.contains("reading the codebase"),
        "a sub-agent's output does not bleed into the parent's view:\n{screen}"
    );

    // Click the sub-agent's row: the view switches to it, and now its transcript
    // is what renders. The list rides in the transcript, so its rows answer to a
    // click — press and release — not to the press alone.
    click_at(&mut h.app, 3, sub_y);
    assert_eq!(h.app.panes.active(), hrdr_app::PaneId(1));

    h.app.logo_visible = true;
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    assert!(
        !h.app.logo_visible,
        "switching panes clears main's logo visibility"
    );
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("reading the codebase"),
        "the sub-agent's own transcript renders when it is the active agent:\n{screen}"
    );
    assert_eq!(
        h.app
            .panes
            .subs()
            .iter()
            .flat_map(|p| p.transcript())
            .filter(|e| matches!(&e.kind, EntryKind::Assistant(s) if s == "reading the codebase"))
            .count(),
        1,
        "its work is folded in once — from its own record, not also from the \
         parent's flattened copy of it"
    );

    // Click main's row to come back.
    let main_y = row_of(&screen, "· main").expect("main is still listed");
    click_at(&mut h.app, 3, main_y);
    assert!(h.app.panes.active().is_main(), "main is always reachable");
}

/// The status bar describes **the agent you are looking at**: its model, its
/// provider, its context gauge, its tokens. A sub-agent runs on its own model
/// against its own window and bills its own tokens, so a bar that always reported
/// the main agent's figures was describing a conversation that wasn't on screen.
///
/// And because the bar reads the same state `/model` writes, `/model` on a
/// sub-agent's view switches *that* agent and the bar shows it — one piece of
/// state, not a display copy.
#[tokio::test]
async fn the_status_bar_and_model_command_follow_the_agent_on_screen() {
    // It picks a model below (`apply_model_choice_for_test` → `apply_choice`), which
    // records the last-used identity — never into the developer's real store.
    let _data_home = isolated_data_home();
    let mut h = Harness::native().await;
    h.app.state_mut().usage = hrdr_app::SessionUsage {
        tokens_in: 5_000,
        last_prompt_tokens: Some(5_000),
        last_completion_tokens: Some(10),
        context_window: Some(200_000),
        ..Default::default()
    };
    // The main agent is an entry in the registry like any other, and its pane is
    // rebuilt from that entry every frame. The *counters* are seeded here; what the
    // agent is running on is published by the agent itself — so the bar cannot show
    // a model the agent is not on.
    h.app.publish_main_agent();
    {
        let mut a = h.app.agent.lock().await;
        // One call: the model and the provider it is served by arrive together.
        a.set_model_ref("claude://opus".parse().unwrap()).unwrap();
        a.set_context_window(Some(200_000));
    }

    let sub = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: 1,
        bg_id: None,
        tool_id: Some("call-1".to_string()),
        label: "explorer".to_string(),
        profile: None,
        model: "qwen3".to_string(),
        provider: Some("local".to_string()),
        base_url: "http://127.0.0.1:8080/v1".to_string(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: Default::default(),
        goal: Default::default(),
        background_tasks: Default::default(),
        // A small local window, most of it already used — nothing like the
        // parent's.
        usage: hrdr_agent::AgentUsage {
            tokens_in: 40_000,
            tokens_out: 2_000,
            last_prompt_tokens: Some(40_000),
            last_completion_tokens: Some(120),
            context_window: Some(64_000),
            cost_usd: 0.0,
            cost_partial: false,
            ..Default::default()
        },
        events: hrdr_agent::event_log(),
        stamp: std::sync::Arc::new(hrdr_agent::StampSource::new()),
        chatgpt_plan: false,
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: Some(hrdr_agent::AgentHandle::new(sub)),
        mailbox: hrdr_agent::Mailbox::new(),
        running: false,
        compacting: false,
        done: true,
        delivered: false,
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention: Default::default(),
        peer_access: false,
    });

    let mut term = Terminal::new(TestBackend::new(100, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("claude://opus") && screen.contains("200.0k"),
        "on main, the bar shows the main agent's model and window:\n{screen}"
    );

    // Switch to the sub-agent: the bar switches with it.
    h.app.focus_pane(hrdr_app::PaneId(1));
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("local://qwen3"),
        "the bar shows the sub-agent's provider://model:\n{screen}"
    );
    assert!(
        screen.contains("64.0k") && !screen.contains("200.0k"),
        "and *its* context window, not the parent's:\n{screen}"
    );
    assert!(
        screen.contains("↑40.0k") && screen.contains("↓2.0k"),
        "and its own token counters:\n{screen}"
    );

    // Picking a model in `/model` now means "switch the model of *this* agent" —
    // the same path the picker's confirm takes.
    h.app
        .apply_model_choice_for_test("openai", "gpt-5", Some(400_000));
    h.settle_switch().await;
    assert_eq!(
        h.app.active_model_ref(),
        "openai://gpt-5".parse().unwrap(),
        "/model switched the agent on screen — provider and model together"
    );
    assert_eq!(
        h.app.registry.with(|v| v
            .iter()
            .find(|e| e.key == 1)
            .map(|e| e.model.clone())
            .unwrap()),
        "gpt-5",
        "the switch lands on the registry — the pane is rebuilt from it every \
         frame, so a pane-only write would be silently undone"
    );
    assert_eq!(
        h.app.state().model.model(),
        "opus",
        "and the main agent is left alone"
    );

    // The bar follows it immediately, window and all.
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("openai://gpt-5") && screen.contains("400.0k"),
        "the bar shows the newly-chosen model and its window:\n{screen}"
    );

    // Coming back to main restores main's chrome.
    h.app.focus_pane(hrdr_app::PaneId::MAIN);
    term.draw(|f| ui::draw(f, &mut h.app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("claude://opus"),
        "back on main, the bar is main's again:\n{screen}"
    );
}

/// A message typed into a **sub-agent's** pane carries its attachments too.
///
/// Worth its own test because the two ways a sub-agent can be given work are not
/// the same path: the model's own `task` / `session_message` carry image or PDF
/// `attachments` validated against the sub-agent's model, while this one — the
/// user typing into a focused pane — goes through `send_to_subagent` and can
/// carry the user's attachments.
#[tokio::test]
async fn an_image_typed_into_a_sub_agent_pane_goes_to_that_sub_agent() {
    let mut h = Harness::new(vec![MockReply::Text("main reply".to_string())]).await;
    let cwd = std::path::PathBuf::from(h.app.current_cwd());
    std::fs::write(cwd.join("shot.png"), png_bytes(64)).unwrap();

    // Registered as already running, so the message is queued as a steer rather
    // than opening a turn — the assertion is about what the send path carries,
    // not about driving a second agent to completion.
    let sub_key = 7_u64;
    let sub_agent = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    h.app.registry.register(hrdr_agent::AgentEntry {
        key: sub_key,
        bg_id: Some(1),
        tool_id: Some("call-1".to_string()),
        label: "explorer".to_string(),
        profile: None,
        model: "haiku".to_string(),
        provider: None,
        base_url: String::new(),
        effort: None,
        auto_compact: true,
        compaction_reserved: 0,
        auto_compact_at: None,
        sandbox: hrdr_tools::SandboxMode::None,
        todos: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        goal: Default::default(),
        background_tasks: Default::default(),
        usage: hrdr_agent::AgentUsage::default(),
        events: hrdr_agent::event_log(),
        stamp: std::sync::Arc::new(hrdr_agent::StampSource::new()),
        chatgpt_plan: false,
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: Some(hrdr_agent::AgentHandle::new(sub_agent)),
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
    });
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(sub_key));

    h.type_str("look at @shot.png");
    h.press(KeyCode::Enter);

    let queued = h
        .app
        .registry
        .take_pending(sub_key)
        .expect("the message reached the sub-agent's queue");
    assert_eq!(
        queued.body.attachments.len(),
        1,
        "the image went to the sub-agent, not to main"
    );
    assert_eq!(queued.body.attachments[0].filename(), "shot.png");
    assert!(
        queued.body.sent.contains("Image 1: `shot.png`"),
        "labelled for the sub-agent's model too: {:?}",
        queued.body.sent
    );
    // And it went *there*: main's queue never saw it.
    assert!(
        h.app.registry.take_pending(hrdr_agent::MAIN_KEY).is_none(),
        "the main agent was not sent the sub-agent's message"
    );
    h.pump().await;
}

/// A sub-agent entry that has **finished** and had its report taken, carrying
/// the `retention` the test needs: the shape a pane is left showing, which
/// `send_prompt` accepts only while a wait is still behind it.
fn finished_subagent_entry(key: u64, retention: hrdr_agent::Retention) -> hrdr_agent::AgentEntry {
    let sub_agent = hrdr_agent::Agent::new(hrdr_agent::AgentConfig::default()).unwrap();
    hrdr_agent::AgentEntry {
        key,
        bg_id: Some(1),
        tool_id: Some("call-1".to_string()),
        label: "explorer".to_string(),
        profile: None,
        model: "haiku".to_string(),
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
        chatgpt_plan: false,
        reasoning_open: false,
        pending_notices: Vec::new(),
        turn: hrdr_agent::TurnStats::default(),
        agent: Some(hrdr_agent::AgentHandle::new(sub_agent)),
        mailbox: hrdr_agent::Mailbox::new(),
        running: false,
        compacting: false,
        done: true,
        delivered: true,
        pinned: false,
        transcript: None,
        transcript_dir: None,
        transcript_stem: None,
        restored: None,
        retention,
        peer_access: false,
    }
}

/// A sub-agent whose retention window has passed is not steered from its pane.
///
/// The same refusal `session_message` gets: the run that held the finished agent's
/// context has been released, so there is nothing behind the pane to run a turn.
/// The user is told, in the pane they typed into — and told it has been
/// *released*, which is the state that refuses, not merely "finished", which is
/// steerable for a window. What was typed survives the refusal whole: the text and
/// the image pasted onto the composer are both back in the box, to redirect or
/// edit.
#[tokio::test]
async fn a_released_sub_agent_is_not_steered_and_the_draft_comes_back() {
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

    // Finished, its answer already the main agent's, and its window over: the
    // wait it armed was 90 s and it settled three minutes ago, so no wait is left
    // behind it — the window is what released it, and the refusal quotes it.
    h.app
        .registry
        .set_retention_window(std::time::Duration::from_secs(90));
    let sub_key = 9_u64;
    h.app.registry.register(finished_subagent_entry(
        sub_key,
        hrdr_agent::Retention {
            finished_at: Some(
                std::time::SystemTime::now()
                    .checked_sub(std::time::Duration::from_secs(180))
                    .expect("the clock is after 1970"),
            ),
            armed_window: Some(std::time::Duration::from_secs(90)),
            ..Default::default()
        },
    ));
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(sub_key));

    h.type_str("one more thing");
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1, "the composer holds it");
    h.press(KeyCode::Enter);

    assert!(
        h.app.registry.take_pending(sub_key).is_none(),
        "nothing was handed to a released sub-agent"
    );
    assert!(
        !h.app
            .registry
            .with(|v| v.iter().any(|e| e.key == sub_key && e.running)),
        "and no fresh turn was started on it"
    );
    assert_eq!(
        h.app.toasts.last_body(),
        Some(
            "that sub-agent has finished and been released — a finished sub-agent is steerable \
             only for its retention window (1m 30s) after its report. Send it to the main agent \
             instead"
        ),
        "the user is told it is released, and quoted the window that released it"
    );
    assert_eq!(
        h.app.panes.active(),
        hrdr_app::PaneId(sub_key),
        "still on its pane: a released run is kept until the prune that drops it"
    );
    assert_eq!(
        h.app.editor.content().trim(),
        "one more thing",
        "the text is back in the box"
    );
    assert_eq!(h.app.pending_attachments.len(), 1, "and so is the image");
    assert_eq!(h.app.pending_attachments[0].filename(), "pasted-1.png");
}

/// A run cancelled **mid-turn** is released too, but its report was discarded
/// rather than delivered — the pane must not send the user looking for an answer
/// that finished and handed one over. The refusal reads the cancel off the
/// registry entry, which is what still knows once the background row is pruned.
#[tokio::test]
async fn a_cancelled_subagent_followup_refusal_says_its_report_was_discarded() {
    let mut h = Harness::new(vec![]).await;

    let sub_key = 9_u64;
    // Cancelled mid-turn: the stretch that was running produced no report.
    h.app.registry.register(finished_subagent_entry(
        sub_key,
        hrdr_agent::Retention {
            cancelled: true,
            ..Default::default()
        },
    ));
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(sub_key));

    h.type_str("one more thing");
    h.press(KeyCode::Enter);

    assert!(
        h.app.registry.take_pending(sub_key).is_none(),
        "nothing was handed to a cancelled sub-agent"
    );
    assert_eq!(
        h.app.toasts.last_body(),
        Some(
            "that sub-agent's run was cancelled and is no longer retained — its report was \
             discarded, so there is nothing to steer. Send it to the main agent instead"
        ),
        "the user is told the report was discarded, not that one arrived"
    );
    assert_eq!(
        h.app.editor.content().trim(),
        "one more thing",
        "the text is back in the box"
    );
}

/// A run whose turn **failed** settles with no wait left behind it and its
/// finish stamped, so the next prompt is refused — but not for a window: it had
/// no wait to hold one. The toast says the turn failed rather than quoting a
/// retention window the run was never steerable in.
#[tokio::test]
async fn a_failed_turn_steer_refusal_names_the_turn_not_a_window() {
    let mut h = Harness::new(vec![]).await;

    let sub_key = 9_u64;
    // Finished with no wait behind it: the failed-turn shape `spawn_background`
    // leaves, which a settle would have kept a wait on for the window.
    h.app.registry.register(finished_subagent_entry(
        sub_key,
        hrdr_agent::Retention {
            finished_at: Some(std::time::SystemTime::now()),
            ..Default::default()
        },
    ));
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(sub_key));

    h.type_str("one more thing");
    h.press(KeyCode::Enter);

    assert!(
        h.app.registry.take_pending(sub_key).is_none(),
        "nothing was handed to a run with no turn behind it"
    );
    assert_ne!(
        h.app.registry.retention_window(),
        std::time::Duration::MAX,
        "a finite window is in force here — the refusal still must not cite it"
    );
    assert_eq!(
        h.app.toasts.last_body(),
        Some(
            "that sub-agent has finished with nothing left to steer: its turn failed, or a \
             cancel took the wait it had, so no further prompt can reach it. Send it to the main \
             agent instead"
        ),
        "the toast tells the user what ended the run, not a window it never sat in"
    );
    assert_eq!(
        h.app.editor.content().trim(),
        "one more thing",
        "the text is back in the box"
    );
}

/// Under the never-release sentinel a refused prompt has no window to blame and
/// none to quote: the toast says a finished sub-agent is steerable only while
/// its own turn is still waiting, which is the state this one is missing.
#[tokio::test]
async fn a_never_release_refusal_quotes_no_window() {
    let mut h = Harness::new(vec![]).await;
    h.app
        .registry
        .set_retention_window(std::time::Duration::MAX);

    let sub_key = 9_u64;
    h.app
        .registry
        .register(finished_subagent_entry(sub_key, Default::default()));
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(sub_key));

    h.type_str("one more thing");
    h.press(KeyCode::Enter);

    assert!(
        h.app.registry.take_pending(sub_key).is_none(),
        "nothing was handed to a run with no turn behind it"
    );
    assert_eq!(
        h.app.toasts.last_body(),
        Some(
            "that sub-agent has finished and been released — a finished sub-agent is steerable \
             only while its own turn is still waiting for a prompt. Send it to the main agent \
             instead"
        ),
        "the sentinel has no window to quote, and the toast does not invent one"
    );
    assert_eq!(
        h.app.editor.content().trim(),
        "one more thing",
        "the text is back in the box"
    );
}

/// **Slice 2 from the pane's side.** A sub-agent that has finished but is still
/// inside its retention window takes a message typed into its pane: the same
/// `send_prompt` rule `session_message` gets, and the message goes to *that* agent's
/// queue, where its waiting run drains it as another turn.
#[tokio::test]
async fn a_finished_sub_agent_inside_its_window_is_steered_from_its_pane() {
    let mut h = Harness::new(vec![]).await;

    let sub_key = 9_u64;
    // Finished just now, and its run is still waiting for one more prompt.
    h.app.registry.register(finished_subagent_entry(
        sub_key,
        hrdr_agent::Retention {
            finished_at: Some(std::time::SystemTime::now()),
            linger: Some(std::sync::Arc::new(tokio::sync::Notify::new())),
            ..Default::default()
        },
    ));
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(sub_key));

    h.type_str("one more thing");
    h.press(KeyCode::Enter);

    let queued = h
        .app
        .registry
        .take_pending(sub_key)
        .expect("the message reached the retained sub-agent's queue");
    assert_eq!(queued.body.sent, "one more thing");
    assert!(
        h.app.registry.take_pending(hrdr_agent::MAIN_KEY).is_none(),
        "the main agent was not sent the sub-agent's message"
    );
    assert_eq!(
        h.app.toasts.last_body(),
        None,
        "nothing was refused, so nothing was said about it"
    );
    h.pump().await;
}

// ---------------------------------------------------------------------------
// Sub-agent lifecycle: a run that outlived the process comes back as a row
// ---------------------------------------------------------------------------

/// **The slice's point.** A session saved with two delegated runs — one whose
/// transcript is still on disk, one whose pointer dangles — comes back with both
/// rows: the first opens onto its saved history, the second says the transcript is
/// gone. Neither is re-delivered as a completion, because neither was ever owed to
/// a main agent that has already read the answer.
#[tokio::test]
async fn a_resumed_session_restores_subagent_rows_and_their_transcripts() {
    let _data_home = isolated_data_home();

    let mut a = Harness::new(vec![MockReply::Text("ready".to_string())]).await;
    a.submit("hello").await;
    a.save_drain().await;
    let id = a
        .app
        .state()
        .id
        .clone()
        .expect("the turn autosaved a session");
    let cwd = a.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &id);
    a.app.active_lock = None;

    // The run whose saved state survives. Its `.jsonl` is the event trail every
    // session keeps; `Session::load_path` folds it back into a transcript.
    let dir = hrdr_app::child_transcript_dir(&cwd, &id);
    std::fs::create_dir_all(&dir).unwrap();
    let stem = "000-explore";
    std::fs::write(
        dir.join(format!("{stem}.jsonl")),
        concat!(
            r#"{"t":"start","model":"model","label":"explorer","prompt":"audit the auth module"}"#,
            "\n",
            r#"{"t":"text","chunk":"the token leak is in auth.rs:42"}"#,
            "\n",
        ),
    )
    .unwrap();
    // The run's settled state snapshot: a real session file, which is what a
    // restore loads (its transcript folds from the `.jsonl` beside it).
    hrdr_app::Session::new(hrdr_app::SessionState {
        name: "explorer".to_string(),
        ..Default::default()
    })
    .save_to_path(&dir.join(format!("{stem}.json")), true)
    .unwrap();

    let run = hrdr_agent::PersistedSubagentRun {
        spawn_bg_id: 3,
        label: "explorer".to_string(),
        profile: None,
        transcript_dir: hrdr_agent::SessionRelativePath::subagent_dir(&id),
        transcript_stem: stem.to_string(),
        model: "local://model".parse().expect("a valid identity"),
        base_url: "http://local/v1".to_string(),
        cwd: hrdr_agent::SessionRelativePath::default(),
        read_only: true,
        allowed_tools: Some(vec!["read".to_string()]),
        sandbox: hrdr_tools::SandboxMode::Read,
        builtin_prisoner: Some(false),
        unix_style_paths: true,
        finished_at: Some(std::time::SystemTime::now()),
        released: false,
        legacy_paths: hrdr_agent::LegacyRunPaths::default(),
    };
    // Retention purged this one — or the run died before it settled. The pointer is
    // in the session file either way.
    let gone = hrdr_agent::PersistedSubagentRun {
        spawn_bg_id: 4,
        label: "gone".to_string(),
        transcript_stem: "001-gone".to_string(),
        ..run.clone()
    };

    let mut session = hrdr_app::Session::load_path(&path, true).unwrap();
    let saved_messages = session.state.messages.len();
    session.state.subagent_runs = vec![run, gone];
    session.save_to_path(&path, true).unwrap();

    let mut b = Harness::new(vec![]).await;
    b.app.resume_locked_path(id.clone(), &path);
    b.app.sync_panes();

    let rows: Vec<String> = b
        .app
        .panes
        .subs()
        .iter()
        .map(|p| p.title().to_string())
        .collect();
    assert_eq!(
        rows,
        vec!["explorer".to_string(), "gone".to_string()],
        "both runs come back as rows — a dangling pointer is not a missing run"
    );

    // The healthy row opens onto the history it left, not an empty pane.
    let healthy = b.app.panes.subs()[0].id.key();
    b.app.focus_pane(hrdr_app::PaneId(healthy));
    let screen = b.render();
    assert!(
        screen.contains("the token leak is in auth.rs:42"),
        "the saved transcript is what the pane shows:\n{screen}"
    );

    // The dangling one says so, rather than rendering blank.
    let gone_key = b.app.panes.subs()[1].id.key();
    b.app.focus_pane(hrdr_app::PaneId(gone_key));
    let screen = b.render();
    assert!(
        screen.contains("transcript gone"),
        "a row whose transcript is gone says so:\n{screen}"
    );

    // Neither is delivered as a new completion: the main transcript mentions no
    // finished task, and the main agent's history gained no result.
    let texts: Vec<String> = b
        .app
        .panes
        .main()
        .transcript()
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::User(t)
            | EntryKind::Assistant(t)
            | EntryKind::System(t)
            | EntryKind::Notice(t)
            | EntryKind::Stats(t)
            | EntryKind::Diff(t) => Some(t.clone()),
            EntryKind::PeerReceived { text, .. } | EntryKind::PeerRelayed { text, .. } => {
                Some(text.clone())
            }
            EntryKind::Reasoning { text, .. } => Some(text.clone()),
            EntryKind::Tool { result, .. } => Some(result.clone()),
            EntryKind::Header => None,
        })
        .collect();
    assert!(
        texts
            .iter()
            .all(|t| !t.contains("finished") && !t.contains("will not report back")),
        "a restored run is history, not a completion: {texts:?}"
    );
    assert!(
        b.app.state().active_background_tasks.is_empty(),
        "and it is not queued as dead background work either"
    );
    assert_eq!(
        b.app.agent.lock().await.messages().len(),
        saved_messages,
        "no sub-agent report was injected into the main agent's history"
    );
}

/// A session that delegated nothing gets no rows: a resume must not invent one, and
/// the switcher stays down.
#[tokio::test]
async fn a_resumed_session_with_no_subagent_runs_shows_no_rows() {
    let _data_home = isolated_data_home();

    let mut a = Harness::new(vec![MockReply::Text("ready".to_string())]).await;
    a.submit("hello").await;
    a.save_drain().await;
    let id = a
        .app
        .state()
        .id
        .clone()
        .expect("the turn autosaved a session");
    let cwd = a.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &id);
    a.app.active_lock = None;

    let mut b = Harness::new(vec![]).await;
    b.app.resume_locked_path(id, &path);
    b.app.sync_panes();

    assert!(
        b.app.panes.subs().is_empty(),
        "nothing was delegated, so there is nothing to restore"
    );
    assert!(
        !b.app.panes.show_switcher(),
        "and no agent list for a list of one"
    );
    assert!(
        b.app
            .registry
            .with(|v| v.iter().all(|e| e.key == hrdr_agent::MAIN_KEY)),
        "the registry holds only the session's own agent"
    );
}

/// A restored row is history, not an agent. Every conversation-scoped command
/// refuses on it and says so — none of them may act on the session's own
/// conversation instead — and typing into the pane hands the message back rather
/// than sending it somewhere else.
#[tokio::test]
async fn conversation_commands_are_refused_on_a_restored_row() {
    let mut h = Harness::new(vec![MockReply::Text("ready".to_string())]).await;
    h.submit("hello").await;
    let main_messages = h.app.agent.lock().await.messages().len();
    let main_model = h.app.state().model.clone();

    let key = h
        .app
        .registry
        .register_restored_run(
            hrdr_agent::PersistedSubagentRun {
                label: "explorer".to_string(),
                ..Default::default()
            },
            vec![hrdr_agent::Entry::assistant(
                "the token leak is in auth.rs:42",
            )],
            hrdr_agent::AgentUsage::default(),
            std::path::Path::new("/"),
        )
        .expect("a run this process never spawned restores");
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(key));

    // `/compact` starts no pass, queues none, and records no turn on the row.
    h.submit("/compact").await;
    assert!(h.app.turn_handle.is_none(), "no compaction was started");
    assert_eq!(h.app.queued_commands(), 0, "none was queued");
    assert_eq!(h.app.toasts.last_body(), Some(hrdr_app::VIEW_ONLY_PANE_MSG));

    // `/model` opens no picker — its pick would switch the session's agent.
    h.submit("/model").await;
    assert!(h.app.model_selector.is_none(), "no model picker opened");
    assert_eq!(h.app.toasts.last_body(), Some(hrdr_app::VIEW_ONLY_PANE_MSG));

    // `/tools` describes no tool set at all.
    h.submit("/tools").await;
    assert!(h.app.popup.is_none(), "no tool list popup");
    assert_eq!(h.app.toasts.last_body(), Some(hrdr_app::VIEW_ONLY_PANE_MSG));

    // Typing goes nowhere, and the words stay in the composer.
    h.type_str("one more thing");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.editor.content(), "one more thing");
    assert_eq!(h.app.toasts.last_body(), Some(hrdr_app::VIEW_ONLY_PANE_MSG));

    // The main conversation is exactly where it was.
    assert_eq!(h.app.agent.lock().await.messages().len(), main_messages);
    assert_eq!(h.app.state().model, main_model);
}

/// The same session adopted again — the run list unchanged — shows the same rows,
/// not two of each: a restore clears the rows of the session just left, and the
/// registry refuses a pointer naming a run it still has live.
#[tokio::test]
async fn restoring_the_same_run_list_twice_does_not_duplicate_rows() {
    let _data_home = isolated_data_home();

    let mut a = Harness::new(vec![MockReply::Text("ready".to_string())]).await;
    a.submit("hello").await;
    a.save_drain().await;
    let id = a
        .app
        .state()
        .id
        .clone()
        .expect("the turn autosaved a session");
    let cwd = a.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &id);
    a.app.active_lock = None;

    // A run that crashed mid-run: its `.jsonl` is there, its snapshot never was.
    let dir = hrdr_app::child_transcript_dir(&cwd, &id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("000-explore.jsonl"),
        concat!(
            r#"{"t":"start","model":"model","label":"explorer","prompt":"audit the auth module"}"#,
            "\n",
            r#"{"t":"text","chunk":"the token leak is in auth.rs:42"}"#,
            "\n",
        ),
    )
    .unwrap();
    let run = hrdr_agent::PersistedSubagentRun {
        label: "explorer".to_string(),
        transcript_dir: hrdr_agent::SessionRelativePath::subagent_dir(&id),
        transcript_stem: "000-explore".to_string(),
        ..Default::default()
    };
    let mut session = hrdr_app::Session::load_path(&path, true).unwrap();
    session.state.subagent_runs = vec![run];
    session.save_to_path(&path, true).unwrap();

    let mut b = Harness::new(vec![]).await;
    b.app.resume_locked_path(id.clone(), &path);
    b.app.sync_panes();
    let titles = |app: &App| -> Vec<String> {
        app.panes
            .subs()
            .iter()
            .map(|p| p.title().to_string())
            .collect()
    };
    assert_eq!(
        titles(&b.app),
        vec!["explorer".to_string()],
        "the resumed run comes back once"
    );

    // The adopt runs again on an unchanged run list.
    b.app.restore_subagent_rows();
    b.app.sync_panes();
    assert_eq!(
        titles(&b.app),
        vec!["explorer".to_string()],
        "an unchanged run list restores the same one row"
    );
    assert_eq!(
        b.app.registry.len(),
        2,
        "the session's agent and one restored run — nothing else"
    );
}

#[cfg(windows)]
#[test]
fn frontend_tool_registration_excludes_restricted_agents() {
    let root = tempfile::tempdir().unwrap();
    let agent_with = |mutate: fn(&mut AgentConfig)| {
        let mut config = AgentConfig {
            cwd: root.path().to_path_buf(),
            sandbox: hrdr_tools::SandboxMode::None,
            ..Default::default()
        };
        mutate(&mut config);
        hrdr_agent::Agent::new(config).unwrap()
    };
    let install =
        |agent: &mut hrdr_agent::Agent| agent.register_tool(Arc::new(hrdr_tools::ReadTool));

    assert!(install(&mut agent_with(|_| {})));
    assert!(!install(&mut agent_with(|config| {
        config.sandbox = hrdr_tools::SandboxMode::Jail;
        config.read_only = true;
    })));
    assert!(!install(&mut agent_with(|config| config.read_only = true)));
    assert!(!install(&mut agent_with(|config| {
        config.allowed_tools = Some(vec!["shell".to_string()]);
    })));
    assert!(!install(&mut agent_with(|config| config.delegated = true)));
}

/// Releasing a finished sub-agent while the user is viewing `main` closes its
/// pane and removes its `/background` row cleanly.
#[tokio::test]
async fn releasing_a_finished_subagent_while_viewing_main_closes_its_pane_and_removes_its_background_row()
 {
    let mut h = Harness::new(vec![]).await;
    let session_id = "held-pane";
    let session_dir = h.app.sessions.cwd_dir(&h.app.current_cwd());
    let dir = hrdr_app::child_transcript_dir(&h.app.current_cwd(), session_id);
    let stem = "000-explore";
    let sub_key = h.app.registry.next_id();

    let mut entry = finished_subagent_entry(
        sub_key,
        hrdr_agent::Retention {
            finished_at: Some(std::time::SystemTime::now()),
            linger: Some(std::sync::Arc::new(tokio::sync::Notify::new())),
            ..Default::default()
        },
    );
    entry.bg_id = Some(7);
    entry.transcript_dir =
        Some(hrdr_agent::ChildTranscriptDir::new(&session_dir, dir.clone()).unwrap());
    entry.transcript_stem = Some(hrdr_agent::SubagentId::new(stem));
    h.app.registry.register(entry);
    h.app
        .registry
        .record_subagent_run(hrdr_agent::PersistedSubagentRun {
            spawn_bg_id: 7,
            label: "explorer".to_string(),
            profile: None,
            transcript_dir: hrdr_agent::SessionRelativePath::subagent_dir(session_id),
            transcript_stem: stem.to_string(),
            model: hrdr_agent::ModelRef::new(hrdr_agent::ProviderName::new("local"), "haiku")
                .unwrap(),
            base_url: String::new(),
            cwd: hrdr_agent::SessionRelativePath::default(),
            read_only: true,
            allowed_tools: None,
            sandbox: hrdr_tools::SandboxMode::None,
            builtin_prisoner: Some(false),
            unix_style_paths: false,
            finished_at: Some(std::time::SystemTime::now()),
            released: false,
            legacy_paths: hrdr_agent::LegacyRunPaths::default(),
        });
    h.app
        .background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 7,
            kind: hrdr_tools::BackgroundKind::Task,
            tool_id: Some("call-1".to_string()),
            label: "explorer".to_string(),
            done: true,
            delivered: true,
            finished_at: Some(std::time::SystemTime::now()),
            result: Some("done".to_string()),
            ..Default::default()
        });
    h.app.sync_panes();

    assert_eq!(h.app.panes.active(), hrdr_app::PaneId::MAIN);
    assert!(
        h.app
            .panes
            .subs()
            .iter()
            .any(|p| p.id == hrdr_app::PaneId(sub_key)),
        "finished sub-agent pane is present before release"
    );
    assert!(
        h.app
            .background_tasks
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.id == 7),
        "background row is present before release"
    );

    assert_eq!(
        h.app.registry.release(sub_key, false),
        hrdr_agent::ReleaseOutcome::Released
    );
    h.app.background_tasks.lock().unwrap().retain(|t| t.id != 7);
    h.app.sync_panes();
    h.render_h(40);

    assert_eq!(h.app.panes.active(), hrdr_app::PaneId::MAIN);
    assert!(
        h.app.panes.subs().is_empty(),
        "released sub-agent pane closes when the user is viewing main"
    );
    assert!(
        h.app.background_tasks.lock().unwrap().is_empty(),
        "released sub-agent background row is removed"
    );
    h.submit("/background").await;
    assert!(
        h.app.popup.is_none(),
        "/background opens no popup after release"
    );
    assert_eq!(h.app.toasts.last_body(), Some("no background commands"));
}

/// Releasing a finished sub-agent while the user is viewing its pane preserves
/// its visible transcript via the view-only restored-row fallback, refuses
/// follow-up sends clearly, and lets the user switch away cleanly.
#[tokio::test]
async fn releasing_a_finished_subagent_while_viewing_its_pane_falls_back_to_view_only_transcript() {
    let mut h = Harness::new(vec![]).await;
    let session_id = "viewed-pane";
    let session_dir = h.app.sessions.cwd_dir(&h.app.current_cwd());
    let dir = hrdr_app::child_transcript_dir(&h.app.current_cwd(), session_id);
    let stem = "001-audit";
    let finding = "audit finding: token leak in auth.rs";
    std::fs::create_dir_all(&dir).unwrap();

    std::fs::write(
        dir.join(format!("{stem}.jsonl")),
        format!(
            "{}\n{}\n",
            r#"{"t":"start","model":"haiku","label":"audit","prompt":"audit auth"}"#,
            serde_json::json!({ "t": "text", "chunk": finding }),
        ),
    )
    .unwrap();
    hrdr_app::Session::new(hrdr_app::SessionState {
        name: "audit".to_string(),
        ..Default::default()
    })
    .save_to_path(&dir.join(format!("{stem}.json")), true)
    .unwrap();

    let sub_key = h.app.registry.next_id();
    let mut entry = finished_subagent_entry(
        sub_key,
        hrdr_agent::Retention {
            finished_at: Some(std::time::SystemTime::now()),
            linger: Some(std::sync::Arc::new(tokio::sync::Notify::new())),
            ..Default::default()
        },
    );
    entry.bg_id = Some(9);
    entry.label = "audit".to_string();
    entry.transcript_dir =
        Some(hrdr_agent::ChildTranscriptDir::new(&session_dir, dir.clone()).unwrap());
    entry.transcript_stem = Some(hrdr_agent::SubagentId::new(stem));
    h.app.registry.register(entry);
    h.app
        .registry
        .record(sub_key, hrdr_agent::AgentEvent::Text(finding.to_string()));
    h.app
        .registry
        .record(sub_key, &hrdr_agent::AgentEvent::TurnDone);
    h.app
        .registry
        .record_subagent_run(hrdr_agent::PersistedSubagentRun {
            spawn_bg_id: 9,
            label: "audit".to_string(),
            profile: None,
            transcript_dir: hrdr_agent::SessionRelativePath::subagent_dir(session_id),
            transcript_stem: stem.to_string(),
            model: hrdr_agent::ModelRef::new(hrdr_agent::ProviderName::new("local"), "haiku")
                .unwrap(),
            base_url: String::new(),
            cwd: hrdr_agent::SessionRelativePath::default(),
            read_only: true,
            allowed_tools: None,
            sandbox: hrdr_tools::SandboxMode::None,
            builtin_prisoner: Some(false),
            unix_style_paths: false,
            finished_at: Some(std::time::SystemTime::now()),
            released: false,
            legacy_paths: hrdr_agent::LegacyRunPaths::default(),
        });
    h.app
        .background_tasks
        .lock()
        .unwrap()
        .push(hrdr_tools::BackgroundTask {
            id: 9,
            kind: hrdr_tools::BackgroundKind::Task,
            tool_id: Some("call-1".to_string()),
            label: "audit".to_string(),
            done: true,
            delivered: true,
            finished_at: Some(std::time::SystemTime::now()),
            result: Some(finding.to_string()),
            ..Default::default()
        });

    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(sub_key));
    let before = h.render_h(40);
    assert_eq!(h.app.panes.active(), hrdr_app::PaneId(sub_key));
    assert!(
        before.contains(finding),
        "live sub-agent pane shows its transcript before release:\n{before}"
    );

    assert_eq!(
        h.app.registry.release(sub_key, false),
        hrdr_agent::ReleaseOutcome::Released
    );
    h.app.background_tasks.lock().unwrap().retain(|t| t.id != 9);
    h.app.sync_panes();
    let after = h.render_h(40);

    let fallback_id = h.app.panes.active();
    assert_ne!(
        fallback_id,
        hrdr_app::PaneId::MAIN,
        "releasing a viewed sub-agent must not drop the user back to main"
    );
    assert!(
        h.app.registry.restored(fallback_id.key()),
        "viewed released pane falls back to a view-only restored row"
    );
    assert!(
        after.contains(finding),
        "view-only fallback pane preserves the visible transcript:\n{after}"
    );

    // Steering the view-only fallback pane is refused cleanly and restores the draft.
    h.type_str("follow-up question");
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.toasts.last_body(),
        Some(hrdr_app::VIEW_ONLY_PANE_MSG),
        "sending into the released view-only pane reports that it is view-only"
    );
    assert_eq!(
        h.app.editor.content(),
        "follow-up question",
        "refused draft is restored to the composer"
    );
    assert!(
        h.app.registry.take_pending(hrdr_agent::MAIN_KEY).is_none(),
        "refused send never leaks to the main agent"
    );

    // Switching away to main works cleanly.
    h.app.focus_pane(hrdr_app::PaneId::MAIN);
    assert_eq!(h.app.panes.active(), hrdr_app::PaneId::MAIN);
    let _ = h.render_h(40);
}

/// A restored sub-agent run whose persisted scope cannot be verified (missing
/// `cwd`, unknown tool in `allowed_tools`) fails closed to view-only and the
/// pane reports the exact reason when the user tries to steer it.
#[tokio::test]
async fn restored_subagent_with_mismatched_scope_stays_view_only_and_reports_reason() {
    let _data_home = isolated_data_home();

    let mut a = Harness::new(vec![MockReply::Text("ready".to_string())]).await;
    a.submit("hello").await;
    a.save_drain().await;
    let id = a.app.state().id.clone().expect("session saved");
    let cwd = a.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &id);
    a.app.active_lock = None;

    let mut b = Harness::new(vec![]).await;
    let b_base_url = b.app.state().base_url.clone();
    let b_model = b.app.state().model.clone();

    let sub_dir = hrdr_app::child_transcript_dir(&cwd, &id);
    std::fs::create_dir_all(&sub_dir).unwrap();
    std::fs::write(
        sub_dir.join("000-badtool.jsonl"),
        "{\"t\":\"start\",\"model\":\"m\",\"label\":\"badtool\",\"prompt\":\"audit\"}\n\
         {\"t\":\"text\",\"chunk\":\"done\"}\n",
    )
    .unwrap();
    let snap_path = sub_dir.join("000-badtool.json");
    let snap_state = hrdr_agent::SessionState {
        name: "badtool".into(),
        read_only: true,
        model: b_model.clone(),
        base_url: b_base_url.clone(),
        cwd: cwd.clone(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("audit"),
            hrdr_agent::Message::assistant("done"),
        ],
        ..Default::default()
    };
    hrdr_app::Session::new(snap_state.persisted())
        .save_to_path(&snap_path, true)
        .unwrap();

    let run = hrdr_agent::PersistedSubagentRun {
        spawn_bg_id: 5,
        label: "badtool".to_string(),
        profile: None,
        transcript_dir: hrdr_agent::SessionRelativePath::subagent_dir(&id),
        transcript_stem: "000-badtool".to_string(),
        model: b_model,
        base_url: b_base_url,
        cwd: hrdr_agent::SessionRelativePath::default(),
        read_only: true,
        allowed_tools: Some(vec!["read".to_string(), "ghost_tool_xyz".to_string()]),
        sandbox: hrdr_tools::SandboxMode::Read,
        builtin_prisoner: Some(false),
        unix_style_paths: true,
        finished_at: Some(std::time::SystemTime::now()),
        released: false,
        legacy_paths: hrdr_agent::LegacyRunPaths::default(),
    };
    let mut session = hrdr_app::Session::load_path(&path, true).unwrap();
    session.state.subagent_runs = vec![run];
    session.save_to_path(&path, true).unwrap();

    b.app.resume_locked_path(id, &path);
    b.app.sync_panes();

    let sub_pane = b
        .app
        .panes
        .subs()
        .first()
        .expect("view-only restored pane should exist");
    let key = sub_pane.id.key();
    assert!(
        b.app.registry.restored(key),
        "mismatched scope must fail closed to view-only"
    );
    b.app.focus_pane(hrdr_app::PaneId(key));
    b.type_str("follow up");
    b.press(KeyCode::Enter);
    assert_eq!(b.app.editor.content(), "follow up");
    let toast = b.app.toasts.last_body().expect("view-only toast shown");
    assert!(
        toast.contains("view-only:") && toast.contains("ghost_tool_xyz"),
        "pane steer toast should explain why the run is view-only: {toast}"
    );
}

/// A restored sub-agent run whose persisted scope matches cleanly is rebuilt
/// into a live steerable agent on resume: typing into its pane sends a turn to
/// the mock server carrying the snapshot's prior messages and appends to its
/// `.jsonl` transcript on disk.
#[tokio::test]
async fn restored_subagent_with_valid_scope_is_steerable_from_its_pane_and_appends_transcript() {
    let _data_home = isolated_data_home();

    let mut a = Harness::new(vec![MockReply::Text("ready".to_string())]).await;
    a.submit("hello").await;
    a.save_drain().await;
    let id = a.app.state().id.clone().expect("session saved");
    let cwd = a.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &id);
    a.app.active_lock = None;

    let mut b = Harness::new(vec![MockReply::Text(
        "pane steer reply after restart".to_string(),
    )])
    .await;
    let base_url = b.app.state().base_url.clone();
    let model = b.app.state().model.clone();

    let sub_dir = hrdr_app::child_transcript_dir(&cwd, &id);
    std::fs::create_dir_all(&sub_dir).unwrap();
    let jsonl_path = sub_dir.join("000-explore.jsonl");
    std::fs::write(
        &jsonl_path,
        "{\"t\":\"start\",\"model\":\"m\",\"label\":\"explorer\",\"prompt\":\"PRIOR_PANE_PROMPT\"}\n\
         {\"t\":\"text\",\"chunk\":\"PRIOR_PANE_ANSWER\"}\n\
         {\"t\":\"end\",\"status\":\"ok\",\"bytes\":17}\n",
    )
    .unwrap();
    let snap_path = sub_dir.join("000-explore.json");
    let snap_state = hrdr_agent::SessionState {
        name: "explorer".into(),
        read_only: true,
        model: model.clone(),
        base_url: base_url.clone(),
        cwd: cwd.clone(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("PRIOR_PANE_PROMPT"),
            hrdr_agent::Message::assistant("PRIOR_PANE_ANSWER"),
        ],
        ..Default::default()
    };
    hrdr_app::Session::new(snap_state.persisted())
        .save_to_path(&snap_path, true)
        .unwrap();

    let run = hrdr_agent::PersistedSubagentRun {
        spawn_bg_id: 42,
        label: "explorer".to_string(),
        profile: None,
        transcript_dir: hrdr_agent::SessionRelativePath::subagent_dir(&id),
        transcript_stem: "000-explore".to_string(),
        model,
        base_url,
        cwd: hrdr_agent::SessionRelativePath::default(),
        read_only: true,
        allowed_tools: Some(vec!["read".to_string()]),
        sandbox: hrdr_tools::SandboxMode::Read,
        builtin_prisoner: Some(false),
        unix_style_paths: true,
        finished_at: Some(std::time::SystemTime::now()),
        released: false,
        legacy_paths: hrdr_agent::LegacyRunPaths::default(),
    };
    let mut session = hrdr_app::Session::load_path(&path, true).unwrap();
    session.state.subagent_runs = vec![run];
    session.save_to_path(&path, true).unwrap();

    b.app.resume_locked_path(id, &path);
    b.app.sync_panes();

    let sub_pane = b
        .app
        .panes
        .subs()
        .first()
        .expect("rebuilt restored pane should exist");
    let key = sub_pane.id.key();
    assert!(
        !b.app.registry.restored(key),
        "valid restored run must be live, not view-only"
    );
    b.app.focus_pane(hrdr_app::PaneId(key));
    b.type_str("PANE_FOLLOWUP_PROMPT");
    b.press(KeyCode::Enter);
    assert!(
        b.app.editor.content().is_empty(),
        "steered message should be accepted from the composer"
    );

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            b.app.sync_panes();
            let text = std::fs::read_to_string(&jsonl_path).unwrap_or_default();
            if text.contains("pane steer reply after restart") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("steered restored sub-agent should append its reply to .jsonl");

    let jsonl = std::fs::read_to_string(&jsonl_path).unwrap();
    assert!(
        jsonl.contains("PRIOR_PANE_ANSWER")
            && jsonl.contains("PANE_FOLLOWUP_PROMPT")
            && jsonl.contains("pane steer reply after restart"),
        "transcript must preserve prior entries and append the steered turn: {jsonl}"
    );
}

/// The main row's type in the agent switcher.
fn main_row_kind(app: &App) -> String {
    hrdr_app::pane_rows(&app.panes)[0].kind.clone()
}

/// The main row's type comes from the launch: the `--agent` profile name the CLI
/// resolves reaches the main pane's row profile through the launch overrides,
/// and the row renders it. A resume shows the profile this launch runs as —
/// without `--agent` that is the built-in main — while the resumed session's own
/// recorded profile stays untouched in its file.
#[tokio::test]
async fn the_main_rows_type_comes_from_the_launch_profile() {
    let _data_home = isolated_data_home();

    // A launch with no `--agent` is the built-in main agent.
    let fresh = Harness::new(vec![]).await;
    assert_eq!(main_row_kind(&fresh.app), "main");

    // A launch with `--agent reviewer`: the same overrides `main.rs` installs.
    let mut launched = Harness::new(vec![MockReply::Text("ok".to_string())]).await;
    launched
        .app
        .set_launch_overrides(hrdr_app::LaunchOverrides {
            profile: Some("reviewer".to_string()),
            ..Default::default()
        });
    launched.app.sync_panes();
    assert_eq!(
        main_row_kind(&launched.app),
        "reviewer",
        "the launch profile is the main row's type"
    );
    // With a second agent the switcher is up, and that is the row it paints.
    launched
        .app
        .registry
        .register(subagent_entry(1, "call-1".to_string(), false));
    launched.app.sync_panes();
    let screen = launched.render();
    assert!(
        screen.contains("· reviewer · main"),
        "the main row reads its type beside its name:\n{screen}"
    );

    // Saved, the session carries the profile — and it reaches the file.
    launched.submit("hello").await;
    launched.save_drain().await;
    let id = launched.app.state().id.clone().expect("session saved");
    let cwd = launched.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &id);
    assert_eq!(
        hrdr_app::Session::load_path(&path, true)
            .unwrap()
            .state
            .profile
            .as_deref(),
        Some("reviewer"),
        "the session file records the profile the session ran as"
    );
    launched.app.active_lock = None;

    // A resume with no `--agent` runs the built-in main agent, so that is what
    // the row says — even over a stale label the pane might still carry — and a
    // re-save keeps the profile the session recorded. The resuming app runs in
    // the session's own directory, so its saves are the file this test reads.
    let session_cwd = std::path::PathBuf::from(&cwd);
    let mut kept =
        Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, |config| {
            config.cwd = session_cwd.clone()
        })
        .await;
    kept.app.panes.main_mut().profile = Some("stale".to_string());
    kept.app.resume_locked_path(id.clone(), &path);
    kept.app.sync_panes();
    assert_eq!(
        main_row_kind(&kept.app),
        "main",
        "a resume with no `--agent` runs, and shows, the built-in main agent"
    );
    kept.app.autosave();
    kept.save_drain().await;
    assert_eq!(
        hrdr_app::Session::load_path(&path, true)
            .unwrap()
            .state
            .profile
            .as_deref(),
        Some("reviewer"),
        "the resumed session's re-save keeps the profile it recorded"
    );
    kept.app.active_lock = None;

    // A resume launched with its own `--agent` shows that one: it is what this
    // run's config was built from.
    let mut overridden =
        Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, |config| {
            config.cwd = session_cwd.clone()
        })
        .await;
    overridden
        .app
        .set_launch_overrides(hrdr_app::LaunchOverrides {
            profile: Some("explorer".to_string()),
            ..Default::default()
        });
    overridden.app.resume_locked_path(id, &path);
    overridden.app.sync_panes();
    assert_eq!(
        main_row_kind(&overridden.app),
        "explorer",
        "a resume launched with `--agent explorer` shows explorer"
    );
    overridden.app.autosave();
    overridden.save_drain().await;
    assert_eq!(
        hrdr_app::Session::load_path(&path, true)
            .unwrap()
            .state
            .profile
            .as_deref(),
        Some("reviewer"),
        "the launch's profile labels the row; the saved record is not rewritten"
    );
    overridden.app.active_lock = None;
}
