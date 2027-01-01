//! The end of a turn or a compaction that is handled late, after something else has
//! started: it ends only what it belongs to.

use std::time::Duration;

use super::*;

/// Drive the turn to its end, its `Done` handled.
pub(super) async fn settle(h: &mut Harness) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while h.app.turn_handle.is_some() || h.app.running() {
            let msg = h.rx.recv().await.expect("turn channel closed");
            h.app.on_turn_msg(msg);
        }
    })
    .await
    .expect("the turn ends and its Done message is handled");
}

/// A harness whose first turn, on "hello there", got these replies.
pub(super) async fn after_first_turn(replies: Vec<MockReply>) -> Harness {
    let mut h = Harness::new(replies).await;
    h.render();
    h.type_str("hello there");
    h.press(KeyCode::Enter);
    settle(&mut h).await;
    h
}

/// A finished one-shot watch whose report nobody has read.
pub(super) fn land_report(h: &mut Harness, id: u64, report: &str) {
    push_background_command(h, id, "shell: watch", "");
    let mut tasks = h.app.background_tasks.lock().unwrap();
    let task = tasks.last_mut().unwrap();
    task.done = true;
    task.result = Some(report.to_string());
}

pub(super) fn count(body: &str, needle: &str) -> usize {
    body.matches(needle).count()
}

pub(super) fn says(h: &Harness, text: &str) -> bool {
    h.app
        .transcript()
        .iter()
        .any(|e| matches!(&e.kind, EntryKind::System(line) if line.contains(text)))
}

/// Handle messages up to the end of a compaction, which is returned unhandled.
pub(super) async fn next_compaction_end(h: &mut Harness) -> TurnMsg {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match h.rx.recv().await.expect("turn channel closed") {
                end @ (TurnMsg::Compacted { .. } | TurnMsg::CacheExpiryCompacted { .. }) => {
                    return end;
                }
                msg => h.app.on_turn_msg(msg),
            }
        }
    })
    .await
    .expect("the compaction ends")
}

/// Its end can be on its way when the user cancels it and sends a message.
#[tokio::test]
async fn a_late_end_of_a_cancelled_compaction_does_not_end_the_turn_that_followed() {
    let _data_home = isolated_data_home();
    for cache_expiry in [false, true] {
        let mut h = after_first_turn(vec![
            MockReply::Text("hi".to_string()),
            MockReply::Text("second answer".to_string()),
        ])
        .await;
        h.type_str("/compact");
        h.press(KeyCode::Enter);
        let mut end = next_compaction_end(&mut h).await;
        if cache_expiry {
            let TurnMsg::Compacted { generation, .. } = end else {
                unreachable!("a /compact")
            };
            end = TurnMsg::CacheExpiryCompacted {
                generation,
                report: None,
            };
        }
        h.press(KeyCode::Esc);
        h.press(KeyCode::Esc);
        assert!(!h.app.running(), "cancelled");
        h.type_str("second question");
        h.press(KeyCode::Enter);
        // Once it has taken its message, nothing is queued that could start another.
        while !h.app.pending().is_empty() {
            tokio::task::yield_now().await;
        }
        let second = h.app.registry.turn_generation(hrdr_agent::MAIN_KEY);

        let said = h.app.transcript().len();
        h.app.on_turn_msg(end);
        assert_eq!(h.app.transcript().len(), said, "it says nothing");
        assert!(h.app.running(), "the turn still runs");
        assert_eq!(
            h.app.registry.turn_generation(hrdr_agent::MAIN_KEY),
            second,
            "and no other replaced it"
        );
        assert!(h.app.turn_handle.is_some(), "and can still be cancelled");
        settle(&mut h).await;
        assert_eq!(user_entries(&h), ["hello there", "second question"]);
    }
}

/// A sub-agent's compaction leaves the session's agent idle, so a turn can take the
/// one slot there is. The compaction ends on its own pane then.
#[tokio::test]
async fn the_end_of_a_sub_agents_compaction_leaves_the_sessions_turn_alone() {
    let _data_home = isolated_data_home();
    const SUB: hrdr_app::PaneId = hrdr_app::PaneId(7);
    let mut h = Harness::new(vec![MockReply::Text("hi".to_string())]).await;
    h.app
        .registry
        .register(subagent_entry(SUB.key(), "parent-sub".to_string(), false));
    h.app.sync_panes();
    assert!(h.app.spawn_compaction_for(SUB, None));
    let end = next_compaction_end(&mut h).await;
    h.type_str("hello there");
    h.press(KeyCode::Enter);
    assert!(h.app.running());

    h.app.on_turn_msg(end);
    assert!(!h.app.registry.is_running(SUB.key()), "its own clock stops");
    assert!(h.app.turn_handle.is_some(), "the turn keeps its handle");
    settle(&mut h).await;
}

/// A sub-agent whose compaction has ended, with that end not handled yet. A message
/// for the session's agent waits behind it.
async fn sub_agents_compaction_with_its_end_unhandled(
    sub: hrdr_app::PaneId,
    restored: bool,
) -> (Harness, TurnMsg) {
    let mut h = Harness::new(vec![MockReply::Text("read it".to_string())]).await;
    let mut entry = subagent_entry(sub.key(), "explorer".to_string(), false);
    if restored {
        entry.restored = Some(Arc::new(hrdr_agent::RestoredRun {
            record: hrdr_agent::PersistedSubagentRun {
                spawn_bg_id: 11,
                label: "explorer".to_string(),
                profile: None,
                transcript_dir: hrdr_agent::SessionRelativePath::parse("left").unwrap(),
                transcript_stem: "000-explore".to_string(),
                model: h.app.state().model.clone(),
                base_url: h.app.state().base_url.clone(),
                cwd: hrdr_agent::SessionRelativePath::default(),
                read_only: true,
                allowed_tools: None,
                sandbox: hrdr_tools::SandboxMode::Read,
                builtin_prisoner: Some(false),
                unix_style_paths: true,
                finished_at: None,
                released: false,
                legacy_paths: hrdr_agent::LegacyRunPaths::default(),
            },
            history: Vec::new(),
            rebuild_error: None,
        }));
    }
    h.app.registry.register(entry);
    h.app.sync_panes();
    assert!(h.app.spawn_compaction_for(sub, None));
    let end = next_compaction_end(&mut h).await;
    (h, end)
}

/// Handle `end`: the slot is free, and the report that waited for it starts a turn.
async fn assert_the_slot_is_freed(h: &mut Harness, end: TurnMsg) {
    land_report(h, 41, "the build is green");
    h.app.maybe_deliver_background();
    assert!(!h.app.running(), "the compaction holds the slot");
    h.app.on_turn_msg(end);
    assert!(h.app.turn_handle.is_none() && !h.app.turn_handle_is_compaction());
    h.app.maybe_deliver_background();
    assert!(h.app.running(), "the report starts its turn");
    settle(h).await;
    let bodies = h._mock.bodies();
    assert_eq!(count(bodies.last().unwrap(), "the build is green"), 1);
}

/// A retained sub-agent takes a steer as a turn of its own, begun while the
/// compaction still has its agent.
#[tokio::test]
async fn a_compaction_whose_sub_agent_was_woken_meanwhile_frees_the_slot() {
    let _data_home = isolated_data_home();
    const SUB: hrdr_app::PaneId = hrdr_app::PaneId(7);
    let (mut h, mut end) = sub_agents_compaction_with_its_end_unhandled(SUB, false).await;
    let TurnMsg::Compacted { result, .. } = &mut end else {
        panic!("the end of a compaction");
    };
    *result = Ok(hrdr_agent::CompactionReport {
        reason: hrdr_agent::CompactionReason::UserRequested,
        before: 10,
        after: 3,
        context_after: 4242,
        prompt_tokens: 0,
        cached_prompt_tokens: None,
        output_tokens: 0,
        cost_usd: None,
        stage: hrdr_agent::ShrinkStage::Full,
        attempts: 1,
    });
    let registry = h.app.registry.clone();
    registry.begin_turn(SUB.key());
    registry.update(SUB.key(), |entry| entry.usage.set_last(Some((100, 5))));
    assert_the_slot_is_freed(&mut h, end).await;
    assert!(registry.is_running(SUB.key()), "its new turn runs on");
    let mut reading = None;
    registry.update(SUB.key(), |entry| reading = entry.usage.last());
    assert_eq!(reading, Some((100, 5)), "the reading is of its new turn");
}

/// A message that waits behind the compaction starts with its end.
#[tokio::test]
async fn a_queued_message_starts_when_a_woken_sub_agents_compaction_ends() {
    let _data_home = isolated_data_home();
    const SUB: hrdr_app::PaneId = hrdr_app::PaneId(7);
    let (mut h, end) = sub_agents_compaction_with_its_end_unhandled(SUB, false).await;
    h.app.registry.begin_turn(SUB.key());
    h.app
        .mailbox
        .send(hrdr_agent::Envelope::user(hrdr_agent::Steer::plain(
            "look at the lathe",
        )));
    h.app.on_turn_msg(end);
    assert!(h.app.running(), "no other event has to come first");
    settle(&mut h).await;
    assert_eq!(
        count(h._mock.bodies().last().unwrap(), "look at the lathe"),
        1
    );
}

#[tokio::test]
async fn a_compaction_whose_sub_agent_a_resume_removed_frees_the_slot() {
    let _data_home = isolated_data_home();
    const SUB: hrdr_app::PaneId = hrdr_app::PaneId(7);
    let (mut h, end) = sub_agents_compaction_with_its_end_unhandled(SUB, true).await;
    let other = hrdr_app::SessionState {
        messages: vec![hrdr_agent::Message::user("another question")],
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        ..Default::default()
    };
    h.app
        .apply_session("other".to_string(), hrdr_app::Session::new(other));
    assert_eq!(h.app.state().id.as_deref(), Some("other"), "not refused");
    assert_eq!(h.app.registry.turn_generation(SUB.key()), 0, "it is gone");
    assert_the_slot_is_freed(&mut h, end).await;
    assert!(
        !says(&h, "compact"),
        "the session that was resumed was not compacted"
    );
}

/// In the new registry the ids start over, so another sub-agent can have the pane
/// of the one that was compacted. A message that waited starts with the end.
#[tokio::test]
async fn a_compaction_of_a_replaced_agent_only_frees_the_slot() {
    let _data_home = isolated_data_home();
    const SUB: hrdr_app::PaneId = hrdr_app::PaneId(7);
    let (mut h, end) = sub_agents_compaction_with_its_end_unhandled(SUB, false).await;
    h.app
        .mailbox
        .send(hrdr_agent::Envelope::user(hrdr_agent::Steer::plain(
            "look at the lathe",
        )));
    h.app.force_jail_agent().expect("jailed");

    h.app
        .registry
        .register(subagent_entry(SUB.key(), "other".to_string(), false));
    h.app.registry.begin_turn(SUB.key());
    h.app.sync_panes();
    h.app.on_turn_msg(end);
    assert!(h.app.registry.is_running(SUB.key()), "its own turn runs on");
    assert!(!says(&h, "compact"), "nothing here was compacted");
    assert!(h.app.running(), "the message starts its turn");
    settle(&mut h).await;
    assert_eq!(
        count(h._mock.bodies().last().unwrap(), "look at the lathe"),
        1
    );
}

/// One slot for both: the second would take it, and the first could not be stopped.
#[tokio::test]
async fn a_compact_behind_a_sub_agents_compaction_waits_for_it() {
    let _data_home = isolated_data_home();
    const SUB: hrdr_app::PaneId = hrdr_app::PaneId(7);
    for typed_on in [SUB, hrdr_app::PaneId::MAIN] {
        let (mut h, end) = sub_agents_compaction_with_its_end_unhandled(SUB, false).await;
        let first = h.app.compaction_turn;
        h.app.focus_pane(typed_on);
        h.type_str("/compact");
        h.press(KeyCode::Enter);
        assert_eq!(h.app.queued_commands(), 1, "queued");
        assert_eq!(h.app.compaction_turn, first, "the first keeps the slot");

        h.app.on_turn_msg(end);
        assert!(says(&h, "compact"), "the first says how it ended");
        assert_eq!(h.app.queued_commands(), 0);
        assert_eq!(
            h.app.compaction_turn.map(|(pane, _)| pane),
            Some(typed_on),
            "the second runs"
        );
        settle(&mut h).await;
    }
}

/// It needs no turn, so it does not wait for the slot.
#[tokio::test]
async fn a_user_commands_output_shows_during_a_sub_agents_compaction() {
    let _data_home = isolated_data_home();
    const SUB: hrdr_app::PaneId = hrdr_app::PaneId(7);
    let (mut h, end) = sub_agents_compaction_with_its_end_unhandled(SUB, false).await;
    land_report(&mut h, 41, "built it");
    h.app.background_tasks.lock().unwrap()[0].user_command = Some("make".to_string());
    h.app.maybe_deliver_background();
    assert!(h.app.background_tasks.lock().unwrap()[0].delivered);
    assert!(!h.app.running(), "and starts no turn");
    h.app.on_turn_msg(end);
}

/// It would run on the session switched to, and the message behind it would be sent
/// there.
#[tokio::test]
async fn a_queued_compact_holds_back_a_resume_and_a_fork() {
    let _data_home = isolated_data_home();
    const SUB: hrdr_app::PaneId = hrdr_app::PaneId(7);
    let (mut h, end) = sub_agents_compaction_with_its_end_unhandled(SUB, false).await;
    h.type_str("/compact");
    h.press(KeyCode::Enter);
    h.type_str("look at the lathe");
    h.press(KeyCode::Enter);
    let id = h.app.state().id.clone();
    let other = hrdr_app::Session::new(hrdr_app::SessionState {
        messages: vec![hrdr_agent::Message::user("another question")],
        jailed: true,
        ..Default::default()
    });
    h.app.apply_session("other".to_string(), other.clone());
    assert_eq!(h.app.state().id, id, "refused");
    let agent = h.app.agent_generation;
    let (jailed, path) = jail_resume::save_jailed_session(&h, "a jailed question");
    let (session, lock) = hrdr_app::Session::open_path(&path, true).expect("free");
    h.app.pending_jailed_resume = Some(crate::app::types::PendingJailedResume::Locked {
        id: jailed,
        session,
        lock,
    });
    h.press(KeyCode::Enter);
    assert!(h.app.pending_jailed_resume.is_none(), "answered");
    assert_eq!(h.app.agent_generation, agent, "nor is the agent replaced");
    let path = h._tmp.path().join("other.json");
    h.app.fork_session("other".to_string(), &path);
    let said = h.app.toasts.last_body().unwrap_or_default();
    assert!(said.contains("a /compact is queued"), "{said}");

    // Both run in the session they were typed in.
    h.app.on_turn_msg(end);
    h.wait_for("the /compact", |msg| {
        matches!(msg, TurnMsg::Compacted { .. })
    })
    .await;
    settle(&mut h).await;
    assert_eq!(user_entries(&h), ["look at the lathe"]);
    h.app.apply_session("other".to_string(), other);
    assert_eq!(h.app.state().id.as_deref(), Some("other"));
}

/// A switch to a smaller context window compacts first, and no turn or compaction
/// of ours ends with it.
#[tokio::test]
async fn what_was_queued_during_a_switchs_compaction_runs_when_it_ends() {
    let _data_home = isolated_data_home();
    let compacting = |h: &Harness, on: bool| {
        h.app
            .registry
            .update(hrdr_agent::MAIN_KEY, |entry| entry.compacting = on);
    };
    for (typed, in_flush) in [
        ("/compact", false),
        ("a question", false),
        ("/compact", true),
    ] {
        let mut h = Harness::new(vec![MockReply::Text("an answer".to_string())]).await;
        compacting(&h, true);
        h.type_str(typed);
        h.press(KeyCode::Enter);
        assert!(h.app.turn_handle.is_none(), "{typed} waits");
        compacting(&h, false);
        h.app.set_flush_in_flight_for_test(in_flush);
        h.app.on_turn_msg(TurnMsg::SwitchComplete(
            hrdr_app::PaneId::MAIN,
            0,
            hrdr_app::SwitchCompletion {
                succeeded: true,
                ..Default::default()
            },
        ));
        assert_eq!(h.app.turn_handle.is_some(), !in_flush, "{typed}");
        if in_flush {
            continue;
        }
        settle(&mut h).await;
        assert!(h.app.pending().is_empty());
        assert_eq!(h.app.resume_refusal(), None);
    }
}
