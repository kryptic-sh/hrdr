//! `/goal`: setting, pausing and clearing it, the note a turn gets, and its
//! todo-panel row.

use super::*;

/// The note `/goal keep releases green` sends the agent.
const GOAL_NOTE: &str = "The user set the goal: keep releases green";

/// How many times `needle` occurs in `body`.
fn occurrences(body: &str, needle: &str) -> usize {
    body.matches(needle).count()
}

/// An idle `/goal <text>` sets the goal to the text at once, and the
/// one note telling the agent opens a turn — reaching the model once, as a
/// note, not as a message the user typed.
#[tokio::test]
async fn an_idle_slash_goal_sets_the_goal_and_opens_a_turn_with_one_note() {
    let mut replies = vec![MockReply::Text("Noted.".to_string())];
    replies.extend((0..4).map(|i| MockReply::Text(format!("spare {i}"))));
    let mut h = Harness::new(replies).await;
    // Render first, so the pane's goal is the agent's own.
    h.render();

    h.type_str("/goal keep releases green");
    h.press(KeyCode::Enter);
    assert_eq!(
        *h.app.goal.lock().unwrap(),
        Some(hrdr_agent::Goal::new("keep releases green".to_string())),
        "set at once, to exactly the text"
    );
    assert!(h.app.running(), "the note opened a turn");

    h.pump().await;
    let bodies = h._mock.bodies();
    assert_eq!(occurrences(&bodies[0], GOAL_NOTE), 1, "{}", bodies[0]);
    let last = bodies.last().unwrap();
    assert_eq!(occurrences(last, GOAL_NOTE), 1, "delivered once: {last}");
    assert!(
        user_entries(&h).is_empty(),
        "the note is not a user message: {:?}",
        user_entries(&h)
    );
    assert_eq!(h.app.queued_commands(), 0);
}

/// A harness whose first turn ("hello") runs a tool round, so a `/goal` typed
/// once the tool has started lands while that turn runs. Spare text replies
/// follow, so the goal reminder's extra round never goes unanswered.
async fn harness_behind_a_running_turn() -> Harness {
    let mut replies = vec![
        MockReply::ToolCall {
            name: "nonexistent_tool".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("first turn done".to_string()),
    ];
    replies.extend((0..4).map(|i| MockReply::Text(format!("spare {i}"))));
    let mut h = Harness::new(replies).await;
    h.render();
    h.type_str("hello");
    h.press(KeyCode::Enter);
    h.wait_for("the tool call", Harness::is_tool_start_event)
        .await;
    h
}

/// `/goal <text>` while a turn runs sets the goal at once and tells the agent
/// by the same note an idle `/goal` sends: the very next request of the running
/// turn carries it, once, and no other turn opens and no command is queued.
#[tokio::test]
async fn a_busy_slash_goal_reaches_the_running_turns_next_request_once() {
    if no_user_shell() {
        return;
    }
    // The turn's tool round runs long enough for `/goal` to land inside it, so
    // the next request is the first one that can carry the note.
    let mut replies = vec![
        MockReply::ToolCall {
            name: "shell".to_string(),
            args: r#"{"command":"sleep 2"}"#.to_string(),
        },
        MockReply::Text("first turn done".to_string()),
    ];
    replies.extend((0..4).map(|i| MockReply::Text(format!("spare {i}"))));
    let mut h = Harness::new(replies).await;
    h.render();
    h.type_str("hello");
    h.press(KeyCode::Enter);
    h.await_tool_start("shell").await;
    h.type_str("/goal keep releases green");
    h.press(KeyCode::Enter);
    assert_eq!(
        *h.app.goal.lock().unwrap(),
        Some(hrdr_agent::Goal::new("keep releases green".to_string())),
        "set at once, while the turn runs"
    );
    assert_eq!(h.app.queued_commands(), 0, "nothing is queued as a command");
    h.render();
    let pending = h.app.registry.pending_messages(hrdr_agent::MAIN_KEY);
    assert_eq!(
        pending.len(),
        1,
        "the waiting note is listed as a queued special"
    );
    assert_eq!(pending[0].text, GOAL_NOTE);
    assert_eq!(pending[0].origin, hrdr_agent::Origin::System);
    assert!(pending[0].is_special() && !pending[0].from_user());
    assert_eq!(h.app.panes.main().pending, pending);

    let mut turns_ended = 0;
    let wait = async {
        loop {
            let msg = h.rx.recv().await.expect("turn channel closed");
            if matches!(msg, TurnMsg::Done(..)) {
                turns_ended += 1;
            }
            h.app.on_turn_msg(msg);
            if !h.app.running() && h.app.turn_handle.is_none() {
                return;
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), wait)
        .await
        .expect("the turn ends");
    assert_eq!(turns_ended, 1, "the note opened no turn of its own");
    let bodies = h._mock.bodies();
    assert_eq!(occurrences(&bodies[0], GOAL_NOTE), 0, "{}", bodies[0]);
    assert_eq!(
        occurrences(&bodies[1], GOAL_NOTE),
        1,
        "the request after the tool round carries it: {}",
        bodies[1]
    );
    let last = bodies.last().unwrap();
    assert_eq!(occurrences(last, GOAL_NOTE), 1, "delivered once: {last}");
    assert_eq!(user_entries(&h), vec!["hello".to_string()]);
    assert!(h.app.pending().is_empty());
}

/// A turn that ends on a text answer with no round boundary after `/goal`
/// leaves the note queued; once that end is handled, the note opens the next
/// turn, as any input queued that late does.
#[tokio::test]
async fn a_note_left_when_the_turn_ends_without_another_round_opens_the_next_turn() {
    let mut replies = vec![MockReply::Text("Noted.".to_string())];
    replies.extend((0..4).map(|i| MockReply::Text(format!("spare {i}"))));
    let mut h = Harness::new(replies).await;
    h.render();
    // A turn in flight whose model has already answered: no round boundary
    // will come to take the note.
    h.app.registry.begin_turn(hrdr_agent::MAIN_KEY);
    h.type_str("/goal keep releases green");
    h.press(KeyCode::Enter);
    assert_eq!(h._mock.request_count(), 0, "nothing reached the model yet");

    h.finish_turn();
    assert!(h.app.running(), "the note opened the next turn");
    h.pump().await;
    let bodies = h._mock.bodies();
    assert_eq!(occurrences(&bodies[0], GOAL_NOTE), 1, "{}", bodies[0]);
    let last = bodies.last().unwrap();
    assert_eq!(occurrences(last, GOAL_NOTE), 1, "delivered once: {last}");
}

/// Cancelling the turn before the note is taken leaves the note queued for the
/// next turn — it never lands in the composer — and the goal stays set.
#[tokio::test]
async fn cancelling_keeps_the_note_queued_and_the_goal_set() {
    let mut h = harness_behind_a_running_turn().await;
    h.type_str("/goal keep releases green");
    h.press(KeyCode::Enter);

    h.app.cancel_turn();
    let pending = h.app.registry.pending_messages(hrdr_agent::MAIN_KEY);
    assert_eq!(pending.len(), 1, "the note stays queued");
    assert_eq!(pending[0].text, GOAL_NOTE);
    assert_eq!(pending[0].origin, hrdr_agent::Origin::System);
    assert!(pending[0].is_special());
    assert_eq!(
        h.app.editor.content(),
        "",
        "the note is not the user's draft"
    );
    assert_eq!(
        *h.app.goal.lock().unwrap(),
        Some(hrdr_agent::Goal::new("keep releases green".to_string()))
    );
}

#[tokio::test]
async fn goal_rows_render_above_todo_rows_in_the_todo_panel() {
    let mut h = Harness::new(vec![
        MockReply::ToolCalls(vec![
            (
                "goal_set".to_string(),
                r#"{"content":"keep releases green"}"#.to_string(),
            ),
            (
                "todo_create".to_string(),
                r#"{"items":[{"content":"write more tests","status":"in_progress"}]}"#.to_string(),
            ),
        ]),
        MockReply::Text("Tracked.".to_string()),
    ])
    .await;

    h.submit("track work").await;

    let screen = h.render();
    let goal_line = screen
        .lines()
        .find(|line| line.contains("○ /goal active"))
        .unwrap_or_else(|| panic!("goal row missing:\n{screen}"));
    // One compact row: the intention itself is not on it.
    assert!(
        !goal_line.contains("keep releases green"),
        "the row carries no goal text: {goal_line}"
    );
    let goal_at = screen.find("○ /goal active").unwrap();
    let todo_at = screen
        .find("write more tests")
        .unwrap_or_else(|| panic!("todo row missing:\n{screen}"));
    assert!(
        goal_at < todo_at,
        "goal row must render above todo row:\n{screen}"
    );
}

/// Clicking the panel's `/goal` row is the same implementation as a bare
/// `/goal`: the goal itself lives in the popup, not the panel.
#[tokio::test]
async fn clicking_the_goal_row_opens_the_goal_popup() {
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "goal_set".to_string(),
            args: r#"{"content":"keep releases green"}"#.to_string(),
        },
        MockReply::Text("Tracked.".to_string()),
    ])
    .await;
    h.submit("track work").await;
    // The first render is what adopts the agent's goal onto the pane.
    let screen = h.render();
    let row = (0..30)
        .find(|&y| {
            screen
                .lines()
                .nth(y as usize)
                .is_some_and(|l| l.contains("○ /goal active"))
        })
        .unwrap_or_else(|| panic!("goal row missing:\n{screen}"));

    click_at(&mut h.app, 2, row);

    let popup = h.app.popup.as_ref().expect("the goal popup is open");
    assert_eq!(popup.text, "goal — pending\n\n○ keep releases green");
}

/// No goal means no goal row: the panel is the tasks alone.
#[tokio::test]
async fn no_goal_means_no_goal_row() {
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "todo_create".to_string(),
            args: r#"{"items":[{"content":"write more tests","status":"in_progress"}]}"#
                .to_string(),
        },
        MockReply::Text("Planned.".to_string()),
    ])
    .await;
    h.submit("make a plan").await;

    let screen = h.render();
    assert!(screen.contains("write more tests"), "{screen}");
    assert!(!screen.contains("/goal active"), "{screen}");
}

/// A paused goal still gets a panel row — the session is holding it — but the
/// label says `paused`, not `active`.
#[tokio::test]
async fn a_paused_goal_shows_a_paused_row() {
    let mut h = Harness::new(vec![]).await;
    h.render();
    *h.app.goal.lock().unwrap() = Some(hrdr_agent::Goal {
        content: "on hold".to_string(),
        status: hrdr_agent::GoalStatus::Paused,
    });

    let screen = h.render();
    assert!(screen.contains("○ /goal paused"), "{screen}");
    assert!(!screen.contains("/goal active"), "{screen}");
    assert!(
        !screen.contains("on hold"),
        "the panel stays compact: {screen}"
    );
}

/// Bare `/goal` shows the goal in the popup and reaches no model.
#[tokio::test]
async fn slash_goal_opens_the_popup_and_sends_no_prompt() {
    let mut h = Harness::new(vec![]).await;
    // Render first: the pane adopts the agent's goal on the first sync.
    h.render();
    *h.app.goal.lock().unwrap() = Some(hrdr_agent::Goal::new("keep releases green".to_string()));

    h.submit("/goal").await;

    let popup = h.app.popup.as_ref().expect("the goal popup is open");
    assert_eq!(popup.text, "goal — pending\n\n○ keep releases green");
    assert_eq!(h._mock.request_count(), 0);

    // Reading again re-opens the popup with the goal as it is NOW, not the one
    // the first read froze. Dismiss first: an open popup swallows input.
    h.press(KeyCode::Esc);
    assert!(h.app.popup.is_none(), "Esc dismissed the popup");
    *h.app.goal.lock().unwrap() = Some(hrdr_agent::Goal::new("ship the docs".to_string()));
    h.submit("/goal").await;
    let popup = h.app.popup.as_ref().expect("the popup is open again");
    assert_eq!(
        popup.text, "goal — pending\n\n○ ship the docs",
        "the second read shows the current goal"
    );
    assert_eq!(h._mock.request_count(), 0);
}

/// `/goal pause`, `/goal resume` and `/goal clear` act on the goal from the
/// frontend, with no model turn, and say what they did — with a goal and
/// without one. A bare `/goal` with none says so.
#[tokio::test]
async fn slash_goal_pause_resume_and_clear_act_on_the_goal_without_a_turn() {
    let mut h = Harness::new(vec![]).await;
    h.render();
    let goal = h.app.goal.clone();
    let reply = async |h: &mut Harness, line: &str| {
        h.submit(line).await;
        h.app.toasts.last_body().unwrap_or_default().to_string()
    };

    assert_eq!(reply(&mut h, "/goal").await, "no goal");
    assert_eq!(reply(&mut h, "/goal pause").await, "no goal to pause");
    assert_eq!(reply(&mut h, "/goal resume").await, "no paused goal");
    assert_eq!(reply(&mut h, "/goal clear").await, "no goal to clear");
    assert_eq!(*goal.lock().unwrap(), None, "no word set a goal");

    *goal.lock().unwrap() = Some(hrdr_agent::Goal::new("keep releases green".to_string()));
    assert_eq!(reply(&mut h, "/goal pause").await, "goal paused");
    assert!(
        goal.lock()
            .unwrap()
            .as_ref()
            .is_some_and(hrdr_agent::Goal::is_paused)
    );
    assert_eq!(reply(&mut h, "/goal pause").await, "goal already paused");
    assert_eq!(reply(&mut h, "/goal resume").await, "goal resumed");
    assert!(
        goal.lock()
            .unwrap()
            .as_ref()
            .is_some_and(hrdr_agent::Goal::is_active)
    );
    assert_eq!(reply(&mut h, "/goal resume").await, "goal already active");
    assert_eq!(reply(&mut h, "/goal clear").await, "goal cleared");
    assert_eq!(*goal.lock().unwrap(), None);
    assert_eq!(h._mock.request_count(), 0, "none of them reached the model");
}

/// The words `/goal` acts on are reserved, whatever their case: `/goal pause`
/// with no goal set pauses nothing and does not become the goal "pause".
#[tokio::test]
async fn the_reserved_goal_words_are_not_goal_text() {
    let mut h = Harness::new(vec![]).await;
    h.render();
    for word in ["pause", "resume", "clear", "Pause"] {
        h.submit(&format!("/goal {word}")).await;
        assert_eq!(
            *h.app.goal.lock().unwrap(),
            None,
            "`/goal {word}` set no goal"
        );
    }
    assert_eq!(h._mock.request_count(), 0);
    assert!(user_entries(&h).is_empty(), "{:?}", user_entries(&h));
}

/// `/goal clear` runs while a turn holds the agent lock. Dispatch is synchronous
/// here on purpose: an implementation that awaited that lock could not have
/// changed the goal before the guard drops — it would have had to wait for the
/// turn instead. The frontend-local commands touch only the goal's own mutex.
#[tokio::test]
async fn slash_goal_clear_does_not_wait_on_the_agent_lock() {
    let mut h = Harness::new(vec![]).await;
    // Render first, so the pane's goal is the agent's own.
    h.render();
    *h.app.goal.lock().unwrap() = Some(hrdr_agent::Goal::new("keep releases green".to_string()));

    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.type_str("/goal clear");
    h.press(KeyCode::Enter);
    drop(guard);

    assert_eq!(*h.app.goal.lock().unwrap(), None);
    assert_eq!(h._mock.request_count(), 0);
}
