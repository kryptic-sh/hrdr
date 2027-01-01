//! Compaction: the idle cache compaction and a `/compact` queued behind a turn.

use super::*;

/// An idle tick compacts the main session while its prompt cache is still warm,
/// replaces the history with the summary, and reports through the turn channel.
#[tokio::test]
async fn an_idle_tick_compacts_while_the_prompt_cache_is_warm() {
    use std::time::{
        Duration,
        Instant,
    };

    let mut h = Harness::new(vec![
        MockReply::Text("Summary of the conversation so far.".into()),
        MockReply::Text("ok".into()),
    ])
    .await;
    {
        let mut agent = h.app.agent.lock().await;
        let big = "x".repeat(120_000);
        for i in 0..3 {
            agent.push_user_note(format!("{big} turn {i}"));
        }
        agent.set_context_window(Some(100_000));
        agent.set_cache_expiry_for_test(
            Some(Duration::from_secs(300)),
            Some(Instant::now() - Duration::from_secs(250)),
            None,
        );
    }

    h.app.maybe_compact_expiring_cache();
    loop {
        let msg = h.rx.recv().await.expect("the compaction task reports");
        let done = matches!(msg, TurnMsg::CacheExpiryCompacted { .. });
        h.app.on_turn_msg(msg);
        if done {
            break;
        }
    }

    let agent = h.app.agent.lock().await;
    assert!(
        agent
            .messages_owned()
            .iter()
            .any(|m| matches!(&m.origin, hrdr_agent::MessageOrigin::Summary(_))),
        "the idle compaction replaced the history with a summary"
    );
}

/// A `/compact` typed while the idle cache-warming compaction runs is queued
/// behind the pass and runs as soon as the pass ends, not after some later turn.
#[tokio::test]
async fn a_compact_typed_during_an_idle_cache_compaction_runs_when_it_ends() {
    use std::time::{
        Duration,
        Instant,
    };

    let mut h = Harness::new(vec![
        MockReply::Text("Summary of the conversation so far.".into()),
        MockReply::Text("ok".into()),
    ])
    .await;
    {
        let mut agent = h.app.agent.lock().await;
        let big = "x".repeat(120_000);
        for i in 0..3 {
            agent.push_user_note(format!("{big} turn {i}"));
        }
        agent.set_context_window(Some(100_000));
        agent.set_cache_expiry_for_test(
            Some(Duration::from_secs(300)),
            Some(Instant::now() - Duration::from_secs(250)),
            None,
        );
    }

    h.app.maybe_compact_expiring_cache();
    assert!(h.app.running(), "the idle pass holds the agent");
    h.type_str("/compact");
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.queued_commands(),
        1,
        "the /compact waits for the pass"
    );

    h.wait_for("the idle compaction", |msg| {
        matches!(msg, TurnMsg::CacheExpiryCompacted { .. })
    })
    .await;
    assert_eq!(h.app.queued_commands(), 0, "it left the queue");
    assert!(
        h.app.turn_handle_is_compaction() && h.app.running(),
        "and runs as the pass ends"
    );
    h.wait_for("the /compact", |msg| {
        matches!(msg, TurnMsg::Compacted { .. })
    })
    .await;
    assert!(!h.app.running(), "nothing else was queued");
}

/// A message sent while the idle cache-warming compaction runs waits for the
/// pass, then opens the turn it was waiting for, instead of sitting queued
/// until the next input.
#[tokio::test]
async fn a_message_sent_during_an_idle_cache_compaction_opens_the_next_turn() {
    use std::time::{
        Duration,
        Instant,
    };

    let mut h = Harness::new(vec![
        MockReply::Text("Summary of the conversation so far.".into()),
        MockReply::Text("ok".into()),
    ])
    .await;
    {
        let mut agent = h.app.agent.lock().await;
        let big = "x".repeat(120_000);
        for i in 0..3 {
            agent.push_user_note(format!("{big} turn {i}"));
        }
        agent.set_context_window(Some(100_000));
        agent.set_cache_expiry_for_test(
            Some(Duration::from_secs(300)),
            Some(Instant::now() - Duration::from_secs(250)),
            None,
        );
    }

    h.app.maybe_compact_expiring_cache();
    assert!(h.app.running(), "the idle pass holds the agent");
    h.type_str("sent mid-pass");
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.pending(),
        vec!["sent mid-pass".to_string()],
        "the message waits for the pass"
    );

    h.wait_for("the idle compaction", |msg| {
        matches!(msg, TurnMsg::CacheExpiryCompacted { .. })
    })
    .await;
    assert!(
        h.app.running(),
        "the queued message opened a turn as the pass ended"
    );
    h.pump().await;

    assert!(h.app.pending().is_empty(), "nothing is left queued");
    let bodies = h._mock.bodies();
    assert_eq!(bodies.len(), 2, "the summary, then the turn");
    assert!(
        bodies[1].contains("sent mid-pass"),
        "the message reached the model"
    );
}

/// A `/compact` typed while the agent is mid-turn is queued, not refused and
/// not steered: it runs after the turn ends. The queued request keeps its
/// summary-steering message, and the queue drains only once the agent is idle.
#[tokio::test]
async fn a_compact_queued_while_busy_runs_after_the_turn_ends() {
    // Reply 1: the turn. Reply 2: the compaction's summary call (a tiny
    // history means the pass reports "nothing to compact yet", still proving
    // it RAN — a model call is only made when there is a head to summarize).
    let mut h = Harness::new(vec![
        MockReply::Text("first turn done".to_string()),
        MockReply::Text("summary".to_string()),
    ])
    .await;

    // Start the turn without pumping: the agent is busy.
    h.type_str("hello");
    h.press(KeyCode::Enter);
    assert!(h.app.running(), "the turn is in flight");

    // The model is busy, so `/compact {msg}` queues instead of running.
    h.type_str("/compact keep the file paths");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.queued_commands(), 1, "the request is queued, not run");
    let screen = h.render();
    assert!(
        screen.contains("compact queued"),
        "the queue notice is in the transcript:\n{screen}"
    );

    // The turn ends; the queued compaction runs and reports.
    h.pump().await;
    assert!(!h.app.running(), "the turn is over");
    assert_eq!(
        h.app.queued_commands(),
        0,
        "the queue drained once the agent was idle"
    );
    let screen = h.render();
    assert!(
        screen.contains("nothing to compact yet"),
        "the compaction ran and reported:\n{screen}"
    );
}

/// Scenario (b): a `/compact` queued during a turn, then a message. The message
/// does not ride in the turn's later rounds; when the turn ends the compaction
/// runs alone, and the message waits for it and then opens its own turn.
#[tokio::test]
async fn a_message_sent_after_a_queued_compact_waits_for_it() {
    // A tool round, so the turn has a later request the message could ride in.
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "nonexistent_tool".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("first turn done".to_string()),
    ])
    .await;

    h.type_str("hello");
    h.press(KeyCode::Enter);
    assert!(h.app.running(), "the turn is in flight");
    h.type_str("/compact keep the file paths");
    h.press(KeyCode::Enter);
    h.type_str("sent after compact");
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.pending(),
        vec!["hello".to_string(), "sent after compact".to_string()],
        "the message shows as queued, after the opener the turn has yet to take"
    );

    h.wait_for("the turn's end", |msg| matches!(msg, TurnMsg::Done(_)))
        .await;
    let bodies = h._mock.bodies();
    assert_eq!(bodies.len(), 2, "the turn made its two requests");
    assert!(
        bodies.iter().all(|b| !b.contains("sent after compact")),
        "the message did not steer the turn the compaction was queued behind"
    );
    assert!(
        h.app.turn_handle_is_compaction(),
        "the queued compaction runs first, alone"
    );
    assert_eq!(
        h.app.pending(),
        vec!["sent after compact".to_string()],
        "the message waits for the compaction"
    );

    h.wait_for("the compaction", |msg| {
        matches!(msg, TurnMsg::Compacted { .. })
    })
    .await;
    assert!(
        h.app.running() && !h.app.turn_handle_is_compaction(),
        "the message opens a turn once the compaction is done"
    );
    h.pump().await;
    assert!(
        h._mock
            .bodies()
            .last()
            .is_some_and(|b| b.contains("sent after compact")),
        "and reaches the model"
    );
    assert!(h.app.pending().is_empty(), "nothing is left queued");
}

/// `/clear` during a turn with a `/compact` queued drops the `/compact` with the
/// conversation it was queued for, and says so after the reset.
#[tokio::test]
async fn clearing_during_a_turn_drops_a_queued_compact_and_says_so() {
    let mut h = Harness::new(vec![MockReply::Text("first turn done".to_string())]).await;
    h.type_str("hello");
    h.press(KeyCode::Enter);
    h.type_str("/compact");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.queued_commands(), 1);

    h.type_str("/clear");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.queued_commands(), 0, "the /compact was dropped");
    let toasts: Vec<String> = h.app.toasts.history().map(|t| t.display_body()).collect();
    assert!(
        toasts
            .iter()
            .any(|t| t == "Dropped 1 queued command(s) with the cleared conversation."),
        "the drop is reported: {toasts:?}"
    );
}

/// Submission order across a queued `/compact`: a message sent before it
/// reaches the model before the compaction starts (in the running turn, or in
/// a turn of its own once that turn ends), then the compaction runs, and only
/// then does the message sent after it reach the model.
#[tokio::test]
async fn messages_before_a_queued_compact_run_first_and_those_after_it_last() {
    let mut h = Harness::new(vec![
        MockReply::ToolCall {
            name: "nonexistent_tool".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("first turn done".to_string()),
    ])
    .await;
    h.type_str("hello");
    h.press(KeyCode::Enter);
    // Past the opener, so the next message is not merged into it.
    h.wait_for("the tool call", Harness::is_tool_start_event)
        .await;
    h.type_str("sent before compact");
    h.press(KeyCode::Enter);
    h.type_str("/compact");
    h.press(KeyCode::Enter);
    h.type_str("sent after compact");
    h.press(KeyCode::Enter);

    let mut at_compaction_start = None;
    let wait = async {
        loop {
            let msg = h.rx.recv().await.expect("turn channel closed");
            let done = matches!(msg, TurnMsg::Compacted { .. });
            h.app.on_turn_msg(msg);
            if at_compaction_start.is_none() && h.app.turn_handle_is_compaction() {
                at_compaction_start = Some(h._mock.bodies());
            }
            if done {
                return;
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), wait)
        .await
        .expect("the compaction ends");
    let bodies = at_compaction_start.expect("the queued compaction started");
    assert!(
        bodies.iter().any(|b| b.contains("sent before compact")),
        "the message sent before the compaction reached the model first"
    );
    assert!(
        bodies.iter().all(|b| !b.contains("sent after compact")),
        "the message sent after it had not"
    );
    assert!(h.app.running(), "the held message opens a turn");
    h.pump().await;
    assert!(
        h._mock
            .bodies()
            .last()
            .is_some_and(|b| b.contains("sent after compact")),
        "and reaches the model last"
    );
}

/// A queued `/compact` whose pane's agent is gone by the time it comes due is
/// refused with a notice, and the messages queued behind it still get their
/// turn instead of waiting on a compaction that never started.
#[tokio::test]
async fn a_refused_queued_compact_does_not_strand_the_messages_behind_it() {
    let mut h = Harness::new(vec![MockReply::Text("first turn done".to_string())]).await;
    const SUB: u64 = 7;
    h.app
        .registry
        .register(subagent_entry(SUB, "parent-sub".to_string(), false));
    h.app.sync_panes();

    h.type_str("hello");
    h.press(KeyCode::Enter);
    h.app.focus_pane(hrdr_app::PaneId(SUB));
    h.type_str("/compact");
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.queued_commands(),
        1,
        "the sub-agent's /compact queued"
    );
    h.app.focus_pane(hrdr_app::PaneId::MAIN);
    h.type_str("sent after compact");
    h.press(KeyCode::Enter);
    // The sub-agent is released before the session's turn ends.
    h.app.registry.with(|v| v.retain(|e| e.key != SUB));

    h.wait_for("the turn's end", |msg| matches!(msg, TurnMsg::Done(_)))
        .await;
    assert!(
        h.app
            .toasts
            .history()
            .any(|toast| toast.body.contains("finished and been released")),
        "the dropped /compact says why: {:?}",
        h.app
            .toasts
            .history()
            .map(|toast| toast.body.clone())
            .collect::<Vec<_>>()
    );
    assert!(
        h.app.running() && !h.app.turn_handle_is_compaction(),
        "the held message opens a turn"
    );
    h.pump().await;
    assert!(
        h._mock
            .bodies()
            .last()
            .is_some_and(|b| b.contains("sent after compact")),
        "and reaches the model"
    );
    assert!(h.app.pending().is_empty(), "nothing is left queued");
}

/// It takes the one task slot there is, but the session's agent is idle.
#[tokio::test]
async fn a_sub_agents_compaction_does_not_make_the_sessions_commands_busy() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    const SUB: u64 = 7;
    h.app
        .registry
        .register(subagent_entry(SUB, "parent-sub".to_string(), false));
    h.app.sync_panes();
    assert!(h.app.spawn_compaction_for(hrdr_app::PaneId(SUB), None));
    assert!(h.app.turn_handle.is_some() && !h.app.running());

    // Refused for what it names, which is looked at only when nothing is busy.
    h.app.submit_input("/cwd no-such-directory".to_string());
    let said = h.app.toasts.last_body().unwrap_or_default();
    assert!(said.contains("not a directory"), "{said}");
    assert_eq!(h.app.resume_refusal(), None);
}

/// Scenario (a): a message sent while a `/compact` runs is sent after it
/// finishes.
#[tokio::test]
async fn a_message_sent_while_a_compact_runs_is_sent_after_it() {
    let mut h = Harness::new(vec![MockReply::Text("answered".to_string())]).await;
    h.submit("hello").await;
    let requests = h._mock.bodies().len();

    h.type_str("/compact");
    h.press(KeyCode::Enter);
    assert!(
        h.app.turn_handle_is_compaction(),
        "an idle /compact runs at once"
    );
    h.type_str("sent mid-compaction");
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.pending(),
        vec!["sent mid-compaction".to_string()],
        "the message waits for the compaction"
    );

    h.wait_for("the compaction", |msg| {
        matches!(msg, TurnMsg::Compacted { .. })
    })
    .await;
    assert!(
        h._mock.bodies()[requests..]
            .iter()
            .all(|b| !b.contains("sent mid-compaction")),
        "nothing reached the model while the compaction ran"
    );
    assert!(h.app.running(), "the message opens a turn once it is done");
    h.pump().await;
    assert!(
        h._mock
            .bodies()
            .last()
            .is_some_and(|b| b.contains("sent mid-compaction")),
        "and reaches the model"
    );
}

/// A `/compact` typed while the agent is idle runs at once: it is not queued
/// and nothing announces a queue.
#[tokio::test]
async fn a_compact_typed_while_idle_runs_at_once() {
    let mut h = Harness::new(vec![]).await;
    h.type_str("/compact");
    h.press(KeyCode::Enter);
    assert!(
        h.app.turn_handle_is_compaction(),
        "the compaction is running"
    );
    assert_eq!(h.app.queued_commands(), 0, "nothing was queued");
    h.pump().await;
    let screen = h.render();
    assert!(
        !screen.contains("compact queued"),
        "no queue notice:\n{screen}"
    );
    assert!(
        screen.contains("nothing to compact yet"),
        "the compaction ran and reported:\n{screen}"
    );
}

/// Two `/compact`s queued back to back during a turn run once: the second
/// replaces the first, which would only summarize the same conversation again.
#[tokio::test]
async fn two_compacts_queued_back_to_back_run_once() {
    let mut h = Harness::new(vec![MockReply::Text("first turn done".to_string())]).await;
    h.type_str("hello");
    h.press(KeyCode::Enter);
    h.type_str("/compact first");
    h.press(KeyCode::Enter);
    h.type_str("/compact second");
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.queued_commands(),
        1,
        "the second replaced the first in the queue"
    );

    h.wait_for("the turn's end", |msg| matches!(msg, TurnMsg::Done(_)))
        .await;
    assert!(h.app.turn_handle_is_compaction(), "a compaction runs");
    assert_eq!(h.app.queued_commands(), 0, "it was the only one queued");
    h.wait_for("the compaction", |msg| {
        matches!(msg, TurnMsg::Compacted { .. })
    })
    .await;
    assert!(
        h.app.turn_handle.is_none() && !h.app.running(),
        "no second compaction follows"
    );
    let screen = h.render();
    assert_eq!(
        screen.matches("nothing to compact yet").count(),
        1,
        "one pass reported:\n{screen}"
    );
}

/// Cancelling a turn hands the messages queued behind a `/compact` back to the
/// composer and drops the `/compact`, saying so: nothing queued runs later.
#[tokio::test]
async fn cancelling_a_turn_drops_a_queued_compact_and_returns_its_messages() {
    let mut h = Harness::new(vec![MockReply::Text("first turn done".to_string())]).await;
    h.type_str("hello");
    h.press(KeyCode::Enter);
    h.type_str("/compact");
    h.press(KeyCode::Enter);
    h.type_str("sent after compact");
    h.press(KeyCode::Enter);

    h.app.cancel_turn();
    assert_eq!(h.app.queued_commands(), 0, "the compaction was dropped");
    assert!(h.app.pending().is_empty(), "nothing is left queued");
    assert_eq!(
        h.app.editor.content(),
        "hello\nsent after compact",
        "the opener the turn had yet to take, then the held message"
    );
    let screen = h.render();
    assert!(
        screen.contains("Dropped 1 queued command(s) on cancellation."),
        "the drop is reported:\n{screen}"
    );
}
