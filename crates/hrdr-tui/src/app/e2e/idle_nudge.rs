//! Idle-wait timed nudges in the TUI: armed only while the session agent is
//! idle with running background work and an unfinished TODO or active goal.

use std::time::{
    Duration,
    Instant,
};

use super::*;

const IDLE_TIMEOUT_SECS: u64 = 1;

async fn harness_with_idle_timeout(replies: Vec<MockReply>) -> Harness {
    Harness::build_with(replies, 50, hrdr_tools::SandboxMode::None, false, |cfg| {
        cfg.idle_nudge_timeout_secs = Some(IDLE_TIMEOUT_SECS)
    })
    .await
}

/// A pending TODO linked to `command_id`, so the turn-end TODO nudge treats it
/// as waiting on that command and leaves the idle timer as the only thing that
/// can fire.
fn push_waiting_todo(h: &App, id: u64, command_id: u64) {
    h.todos
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(hrdr_agent::Todo {
            id,
            content: format!("collect command #{command_id} output"),
            status: "pending".to_string(),
            evidence: None,
            waits_on: Some(command_id),
        });
}

async fn nudge_messages(h: &Harness) -> Vec<String> {
    let agent = h.app.agent.lock().await;
    agent
        .messages()
        .iter()
        .filter(|m| m.origin == hrdr_agent::MessageOrigin::Nudge)
        .filter_map(|m| m.content.clone())
        .collect()
}

/// Collect Nudge-origin texts from the agent's own history (outside a turn).
async fn nudge_count(h: &Harness) -> usize {
    nudge_messages(h).await.len()
}

/// Drive `rx` until `turn_handle` is cleared and `running()` is false, then drain
/// any trailing messages. `pump` alone stops on `running()` (which `RunGuard`
/// clears inside the task) before `Done` has cleared `turn_handle`.
async fn settle(h: &mut Harness) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while h.app.turn_handle.is_some() || h.app.running() {
            match h.rx.recv().await {
                Some(msg) => h.app.on_turn_msg(msg),
                None => break,
            }
        }
        while let Ok(msg) = h.rx.try_recv() {
            h.app.on_turn_msg(msg);
        }
    })
    .await
    .expect("the turn ends and its Done message is handled");
}

#[tokio::test]
async fn an_idle_agent_waiting_on_background_work_is_nudged_after_the_timeout() {
    // Spare replies cover both the first turn the idle nudge opens and a
    // potential turn-end nudge if anything went wrong.
    let mut h = harness_with_idle_timeout(vec![
        MockReply::Text("checked on the background command".to_string()),
        MockReply::Text("spare".to_string()),
    ])
    .await;
    h.render();
    push_background_command(&mut h, 36, "shell: gatr job -- cargo nextest run", "");
    push_waiting_todo(&h.app, 5, 36);

    let start = Instant::now();
    h.app.maybe_idle_nudge_at(start);
    assert_eq!(
        h.app.idle_nudge_deadline(),
        Some(start + Duration::from_secs(1))
    );
    assert!(!h.app.running(), "seeding the timer starts no turn");

    // Before the timeout: still armed, nothing queued, no turn.
    h.app
        .maybe_idle_nudge_at(start + Duration::from_millis(500));
    assert!(!h.app.running());
    assert_eq!(h._mock.request_count(), 0);

    // Past the timeout: the nudge note opens a turn.
    h.app.maybe_idle_nudge_at(start + Duration::from_secs(2));
    assert!(
        h.app.running(),
        "an elapsed idle wait on running work starts a turn"
    );
    assert_eq!(
        h.app.idle_nudge_deadline(),
        None,
        "turn start clears idle deadline"
    );
    settle(&mut h).await;

    let nudges = nudge_messages(&h).await;
    assert_eq!(nudges.len(), 1, "exactly one Nudge message: {nudges:?}");
    assert!(
        nudges[0].contains("background command #36: shell: gatr job -- cargo nextest run"),
        "{nudges:?}"
    );
    assert!(
        nudges[0].contains("Unfinished TODO items: 1."),
        "{nudges:?}"
    );

    // The model saw the nudge once.
    let bodies = h._mock.bodies();
    assert_eq!(
        bodies
            .iter()
            .filter(|b| b.contains("Idle nudge: no turn is running"))
            .count(),
        1,
        "model asked once with the idle nudge: {bodies:?}"
    );

    // A Notice was recorded (folded into the pane transcript by sync_panes)
    // and no user transcript entry was created.
    assert!(
        h.app.panes.main().transcript().iter().any(|e| matches!(
            &e.kind,
            EntryKind::System(t) if t == hrdr_agent::IDLE_NUDGE_NOTICE
        )),
        "idle-nudge Notice recorded in pane transcript: {:?}",
        h.app.panes.main().transcript()
    );
    assert!(
        user_entries(&h).is_empty(),
        "the idle nudge is not a user transcript entry: {:?}",
        user_entries(&h)
    );
    assert!(
        !h.app.panes.main().transcript().is_empty(),
        "notice is visible in pane"
    );
}

#[tokio::test]
async fn an_idle_agent_without_background_work_is_not_nudged_after_the_timeout() {
    let mut h = harness_with_idle_timeout(vec![MockReply::Text("spare".to_string())]).await;
    h.render();
    h.app
        .todos
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(hrdr_agent::Todo {
            id: 5,
            content: "unfinished but nothing running".to_string(),
            status: "pending".to_string(),
            evidence: None,
            waits_on: None,
        });

    let start = Instant::now();
    h.app.maybe_idle_nudge_at(start);
    assert_eq!(
        h.app.idle_nudge_deadline(),
        None,
        "no running work arms no timer"
    );
    h.app.maybe_idle_nudge_at(start + Duration::from_secs(60));
    assert!(!h.app.running());
    assert_eq!(h._mock.request_count(), 0);
    assert_eq!(nudge_count(&h).await, 0);
}

#[tokio::test]
async fn a_paused_goal_does_not_arm_the_idle_nudge() {
    let mut h = harness_with_idle_timeout(vec![MockReply::Text("spare".to_string())]).await;
    h.render();
    {
        let mut goal = h
            .app
            .goal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *goal = Some(hrdr_agent::Goal::new("ship it".to_string()));
        if let Some(g) = goal.as_mut() {
            g.pause();
        }
    }
    push_background_command(&mut h, 36, "shell: sleep 999", "");

    let start = Instant::now();
    h.app.maybe_idle_nudge_at(start);
    assert_eq!(h.app.idle_nudge_deadline(), None);
    h.app.maybe_idle_nudge_at(start + Duration::from_secs(10));
    assert!(!h.app.running());
    assert_eq!(nudge_count(&h).await, 0);
}

#[tokio::test]
async fn idle_nudge_disabled_with_zero_never_fires() {
    let mut h = harness_with_idle_timeout(vec![MockReply::Text("spare".to_string())]).await;
    h.app.cfg.idle_nudge_timeout_secs = Some(0);
    h.render();
    push_background_command(&mut h, 36, "shell: sleep 999", "");
    push_waiting_todo(&h.app, 5, 36);

    let start = Instant::now();
    h.app.maybe_idle_nudge_at(start);
    assert_eq!(h.app.idle_nudge_deadline(), None);
    h.app.maybe_idle_nudge_at(start + Duration::from_secs(3600));
    assert!(!h.app.running());
    assert_eq!(h._mock.request_count(), 0);

    // Setting it to None also disables.
    h.app.cfg.idle_nudge_timeout_secs = None;
    h.app.maybe_idle_nudge_at(start + Duration::from_secs(7200));
    assert!(!h.app.running());
}

#[tokio::test]
async fn the_idle_nudge_fires_again_after_another_full_interval() {
    let mut h = harness_with_idle_timeout(vec![
        MockReply::Text("still checking".to_string()),
        MockReply::Text("still checking again".to_string()),
    ])
    .await;
    h.render();
    push_background_command(&mut h, 36, "shell: sleep 999", "");
    push_waiting_todo(&h.app, 5, 36);

    let start = Instant::now();
    h.app.maybe_idle_nudge_at(start);
    h.app.maybe_idle_nudge_at(start + Duration::from_secs(2));
    assert!(h.app.running());
    settle(&mut h).await;

    // Re-seed from when the turn ended and fire again after a full interval.
    let settled = Instant::now();
    h.app.maybe_idle_nudge_at(settled);
    assert_eq!(
        h.app.idle_nudge_deadline(),
        Some(settled + Duration::from_secs(1))
    );
    h.app
        .maybe_idle_nudge_at(settled + Duration::from_millis(500));
    assert!(
        !h.app.running(),
        "user/turn reset restarts the full interval"
    );
    h.app.maybe_idle_nudge_at(settled + Duration::from_secs(2));
    assert!(h.app.running(), "fires again on the next interval");
    settle(&mut h).await;

    assert_eq!(nudge_count(&h).await, 2);
    assert_eq!(user_entries(&h).len(), 0);
}

#[tokio::test]
async fn user_input_and_busy_state_reset_the_idle_deadline() {
    let mut h = harness_with_idle_timeout(vec![MockReply::Text("spare".to_string())]).await;
    h.render();
    push_background_command(&mut h, 36, "shell: sleep 999", "");
    push_waiting_todo(&h.app, 5, 36);

    let start = Instant::now();
    h.app.maybe_idle_nudge_at(start);
    assert!(h.app.idle_nudge_deadline().is_some());

    // Busy state clears the deadline immediately.
    h.app.flush_in_flight = true;
    h.app
        .maybe_idle_nudge_at(start + Duration::from_millis(100));
    assert_eq!(h.app.idle_nudge_deadline(), None);
    assert!(!h.app.running());
    h.app.flush_in_flight = false;

    // User activity resets an armed timer back to unarmed.
    h.app
        .maybe_idle_nudge_at(start + Duration::from_millis(200));
    assert!(h.app.idle_nudge_deadline().is_some());
    h.app.note_idle_nudge_activity();
    assert_eq!(h.app.idle_nudge_deadline(), None);

    // Queued mailbox work on the registry entry suppresses arming.
    h.app.registry.with(|entries| {
        if let Some(e) = entries.iter().find(|e| e.key == hrdr_agent::MAIN_KEY) {
            e.mailbox
                .send(hrdr_agent::Envelope::user(hrdr_agent::Steer::plain(
                    "user input",
                )));
        }
    });
    h.app
        .maybe_idle_nudge_at(start + Duration::from_millis(300));
    assert_eq!(h.app.idle_nudge_deadline(), None);
    assert!(!h.app.running());
    assert_eq!(nudge_count(&h).await, 0);
}

#[tokio::test]
async fn the_idle_nudge_deadline_wakes_the_event_wait_as_animation() {
    let mut h = harness_with_idle_timeout(vec![MockReply::Text("spare".to_string())]).await;
    h.render();
    push_background_command(&mut h, 36, "shell: sleep 999", "");
    push_waiting_todo(&h.app, 5, 36);

    let now = Instant::now();
    h.app.maybe_idle_nudge_at(now);
    let deadline = h.app.idle_nudge_deadline().expect("deadline armed");
    assert_eq!(h.app.next_event_wake(None), Some(deadline));
    assert!(
        h.app
            .next_event_wake(Some(deadline - Duration::from_millis(100)))
            == Some(deadline - Duration::from_millis(100)),
        "next_event_wake takes the minimum of deferred, file-watch and idle deadlines"
    );
    let mut events = futures_util::stream::pending();
    let mut ticker = tokio::time::interval(Duration::from_secs(3600));
    ticker.tick().await;
    let wake = tokio::time::timeout(
        Duration::from_secs(5),
        crate::tui::wait_for_event_until(
            &h.app,
            &mut events,
            &mut h.rx,
            &mut ticker,
            h.app.idle_nudge_deadline(),
        ),
    )
    .await
    .expect("the idle deadline must wake the event wait");
    assert!(matches!(wake, crate::tui::Wake::Animation));
}
