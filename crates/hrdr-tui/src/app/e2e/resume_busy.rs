//! Resuming a session while the agent lock is busy: pending handovers,
//! superseded switches, deferred conversation work and the busy-lock state.

use super::*;

/// A history large enough that a switch to a small context window compacts it
/// when the switch sees it as still current.
fn long_switch_history() -> Vec<hrdr_agent::Message> {
    let mut messages = vec![hrdr_agent::Message::system("sys")];
    for i in 0..12 {
        messages.push(hrdr_agent::Message::user(format!(
            "user-{i}-{}",
            "u".repeat(6_000)
        )));
        messages.push(hrdr_agent::Message::assistant(format!(
            "assistant-{i}-{}",
            "a".repeat(6_000)
        )));
    }
    messages
}

/// A switch target whose window the compacted history fits and the original
/// does not: without `/new` the same switch compacts and lands.
const COMPACTING_SWITCH_WINDOW: u32 = 60_000;

/// The harness the held-endpoint switch tests share: a launch identity on
/// `provider` pointed at `held`, with the compaction knobs (a small configured
/// window, no tail/reserve/preserve) when the test needs the switch to compact
/// the long history first.
async fn held_endpoint_harness(
    held: &HeldEndpoint,
    provider: &str,
    launch: &str,
    compacting: bool,
) -> Harness {
    let url = held.url.clone();
    let launch_uses_held = launch.starts_with(&format!("{provider}://"));
    let provider = provider.to_string();
    let launch: hrdr_agent::ModelRef = launch.parse().unwrap();
    Harness::build_with(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        move |cfg| {
            cfg.model = launch;
            if launch_uses_held {
                cfg.base_url = url.clone();
            }
            if compacting {
                cfg.context_window = Some(1000);
                cfg.compaction_tail_turns = 0;
                cfg.compaction_reserved = 0;
                cfg.preserve_recent_tokens = 0;
            }
            cfg.providers.insert(
                provider,
                hrdr_agent::ProviderConfig {
                    base_url: url,
                    remote: Some(false),
                    ..Default::default()
                },
            );
        },
    )
    .await
}

/// An exit while the agent still holds the pre-resume history must not write
/// that short history over the resumed session's file — both while the lock is
/// still busy (handover pending) and after it frees (handover applied).
#[tokio::test]
async fn exiting_after_a_resume_keeps_the_saved_history() {
    for hold_lock in [true, false] {
        save_on_exit_after_resume_keeps_history(hold_lock).await;
    }
}

async fn save_on_exit_after_resume_keeps_history(hold_lock: bool) {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let saved = hrdr_app::SessionState {
        name: "Kept Messages".into(),
        cwd: h.app.current_cwd(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("earlier question"),
            hrdr_agent::Message::assistant("earlier answer"),
        ],
        transcript: vec![Entry::user("earlier question")],
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&saved, true).unwrap().unwrap();
    let saved_id = outcome.id.clone();
    drop(outcome);
    let cwd = h.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &saved_id);

    let agent = h.app.agent.clone();
    let mut guard = Some(agent.lock().await);
    h.app.auto_resume_state(saved, saved_id.clone());
    if !hold_lock {
        guard.take();
    }

    h.app
        .save_on_graceful_exit()
        .await
        .expect("the exit save lands");
    drop(guard);

    let file = hrdr_app::Session::load_path(&path, true).unwrap();
    let contents: Vec<String> = file
        .state
        .messages
        .iter()
        .filter_map(|m| m.content.clone())
        .collect();
    assert!(
        contents.iter().any(|c| c == "earlier question"),
        "hold_lock={hold_lock}: exit overwrote the resumed question: {contents:?}"
    );
    assert!(
        contents.iter().any(|c| c == "earlier answer"),
        "hold_lock={hold_lock}: exit overwrote the resumed answer: {contents:?}"
    );
}

/// Two resumes while the lock is held: the last one wins, and the older
/// handover never lands later.
#[tokio::test]
async fn a_second_resume_while_the_lock_is_held_supersedes_the_first() {
    let mut h = Harness::new(vec![]).await;
    let mk = |marker: &str| hrdr_app::SessionState {
        name: marker.to_string(),
        cwd: h.app.current_cwd(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user(marker),
        ],
        transcript: vec![Entry::user(marker)],
        ..Default::default()
    };
    let saved_a = mk("handover A");
    let saved_b = mk("handover B");

    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app.auto_resume_state(saved_a, "session-a".to_string());
    h.app.auto_resume_state(saved_b, "session-b".to_string());
    drop(guard);

    let (messages, session_id) = {
        let a = h.app.agent.lock().await;
        (a.messages_owned(), a.session_id().to_string())
    };
    let contents: Vec<String> = messages.iter().filter_map(|m| m.content.clone()).collect();
    assert!(
        contents.iter().any(|c| c == "handover B"),
        "the last resume's history did not reach the agent: {contents:?}"
    );
    assert!(
        !contents.iter().any(|c| c == "handover A"),
        "the older handover landed as well: {contents:?}"
    );
    assert_eq!(session_id, "session-b", "the last resume's id won");
}

/// Two resumes onto the same second provider while the lock is held: the later
/// resume supersedes the earlier one and must still switch the agent onto that
/// provider's model.
#[tokio::test]
async fn two_resumes_onto_the_same_second_provider_land_on_its_model() {
    let mut h = Harness::with_offline_zen(vec![]).await;
    let cwd = h.app.current_cwd();
    let mk = |marker: &str| hrdr_app::SessionState {
        name: marker.to_string(),
        cwd: cwd.clone(),
        model: "zen://kimi-k2".parse().unwrap(),
        base_url: OFFLINE_ENDPOINT.to_string(),
        messages: vec![hrdr_agent::Message::user(marker)],
        usage: hrdr_app::SessionUsage {
            context_window: Some(200_000),
            ..Default::default()
        },
        ..Default::default()
    };

    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app
        .auto_resume_state(mk("resume a"), "resume-a".to_string());
    h.app
        .auto_resume_state(mk("resume b"), "resume-b".to_string());
    drop(guard);

    h.wait_for("the second resume's switch", |m| {
        matches!(m, TurnMsg::SwitchComplete(..))
    })
    .await;
    h.app.sync_panes();

    let a = h.app.agent.lock().await;
    assert_eq!(
        a.model_ref().to_string(),
        "zen://kimi-k2",
        "both resumes were on the second provider, yet the agent stayed on the launch model"
    );
    assert!(
        a.messages_owned()
            .iter()
            .any(|m| m.content.as_deref() == Some("resume b")),
        "the second resume's history is missing: {:?}",
        a.messages_owned()
    );
    drop(a);
    assert_eq!(
        h.app.state().model.to_string(),
        "zen://kimi-k2",
        "the status bar shows the identity the agent is on"
    );
}

/// `/model X` then `/new` while the lock is held ends on X in the empty
/// conversation, records X as the last model, and compacts none of the old
/// conversation: `/new` keeps the picked model.
#[tokio::test]
async fn a_model_pick_then_new_keeps_the_picked_model_and_records_it() {
    let _data_home = isolated_data_home();
    let mut h = Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, |cfg| {
        let url = cfg.base_url.clone();
        cfg.compaction_tail_turns = 0;
        cfg.compaction_reserved = 0;
        cfg.preserve_recent_tokens = 0;
        cfg.providers.insert(
            "second".to_string(),
            hrdr_agent::ProviderConfig {
                base_url: url,
                remote: Some(false),
                ..Default::default()
            },
        );
    })
    .await;
    let agent = h.app.agent.clone();
    let mut guard = agent.lock().await;
    guard.set_messages(long_switch_history());
    h.app
        .apply_model_choice_for_test("second", "kimi-k2", Some(COMPACTING_SWITCH_WINDOW));
    h.type_str("/new");
    h.press(KeyCode::Enter);
    drop(guard);

    let completion = h.await_switch_completion().await;
    assert!(
        completion.succeeded,
        "/new keeps the model the pick was switching to: {completion:?}"
    );

    h.app.sync_panes();
    assert_eq!(
        h.app.state().model.to_string(),
        "second://kimi-k2",
        "the status bar is on the picked model"
    );
    assert_eq!(
        hrdr_agent::load_last_model().map(|m| m.to_string()),
        Some("second://kimi-k2".to_string()),
        "the pick was recorded as the last model"
    );
    let a = h.app.agent.lock().await;
    assert!(
        a.messages_owned()
            .iter()
            .all(|m| m.role != hrdr_agent::MessageRole::User),
        "/new left a user message from the old conversation: {:?}",
        a.messages_owned()
    );
    drop(a);
    assert!(
        h._mock.bodies().is_empty(),
        "the switch compacted the old conversation /new was replacing: {:?}",
        h._mock.bodies()
    );
}

/// The `/resume` picker refuses on the same condition as the typed command
/// (`is_busy`): a compaction, like a running turn, blocks the session swap.
#[tokio::test]
async fn a_picker_resume_during_compaction_is_refused_like_the_typed_command() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let saved = hrdr_app::SessionState {
        name: "saved".into(),
        cwd: h.app.current_cwd(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![hrdr_agent::Message::user("saved message")],
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&saved, true).unwrap().unwrap();
    let id = outcome.id.clone();
    drop(outcome);
    let path = hrdr_app::session_file_path(&h.app.current_cwd(), &id);
    h.app
        .registry
        .update(hrdr_agent::MAIN_KEY, |e| e.compacting = true);
    h.app.pending_auto_resume = true;
    let generation = h.app.auto_resume_generation;

    h.app.resume_locked_path(id.clone(), &path);
    assert!(
        h.app.state().id.is_none(),
        "the picker resumed a session while a compaction was running"
    );
    assert!(
        h.app.pending_auto_resume,
        "a refused resume cancelled the pending auto-resume"
    );
    assert_eq!(
        h.app.auto_resume_generation, generation,
        "a refused resume invalidated the pending auto-resume"
    );
    let a = h.app.agent.lock().await;
    assert!(
        !a.messages_owned()
            .iter()
            .any(|m| m.content.as_deref() == Some("saved message")),
        "the resumed history reached the agent during a compaction"
    );
}

/// A user's model pick is refused during a compaction, like a running turn.
#[tokio::test]
async fn a_model_choice_during_compaction_is_refused() {
    let _data_home = isolated_data_home();
    let mut h = Harness::with_offline_zen(vec![]).await;
    h.app
        .registry
        .update(hrdr_agent::MAIN_KEY, |e| e.compacting = true);
    let mut host = super::super::commands::TuiHost {
        app: &mut h.app,
        from_hub: false,
        hub_error: None,
    };
    let err = hrdr_app::apply_choice(&mut host, "zen", "kimi-k2".to_string(), Some(200_000))
        .expect_err("a model pick went through during a compaction");
    assert!(
        err.contains("busy"),
        "the refusal did not name the busy state: {err}"
    );
    let a = h.app.agent.lock().await;
    assert_eq!(
        a.model_ref().to_string(),
        "local://test-model",
        "the refused pick moved the agent"
    );
}

/// `/new` while an adoption switch is pending keeps the picked model (the
/// resumed session's): the switch still lands, and the bar, state and agent
/// agree on the identity it adopted.
#[tokio::test]
async fn new_during_an_adoption_switch_leaves_bar_state_and_agent_agreeing() {
    let mut h = Harness::with_offline_zen(vec![]).await;
    let saved = hrdr_app::SessionState {
        name: "a".into(),
        cwd: h.app.current_cwd(),
        model: "zen://kimi-k2".parse().unwrap(),
        base_url: OFFLINE_ENDPOINT.to_string(),
        messages: vec![hrdr_agent::Message::user("resume a")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(200_000),
            ..Default::default()
        },
        ..Default::default()
    };

    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app.auto_resume_state(saved, "resume-a".to_string());
    assert!(
        h.app.adoption_switch.is_some(),
        "the adoption switch is outstanding"
    );
    h.type_str("/new");
    h.press(KeyCode::Enter);
    drop(guard);

    h.settle_switch().await;
    assert!(h.app.adoption_switch.is_none(), "the switch settled");
    h.app.sync_panes();

    let a = h.app.agent.lock().await;
    assert_eq!(a.model_ref().to_string(), "zen://kimi-k2");
    assert!(
        a.messages_owned()
            .iter()
            .all(|m| m.role != hrdr_agent::MessageRole::User),
        "/new left the resumed conversation's message: {:?}",
        a.messages_owned()
    );
    drop(a);
    assert_eq!(h.app.state().model.to_string(), "zen://kimi-k2");
    assert_eq!(h.app.active_model_ref().to_string(), "zen://kimi-k2");
}

/// A model pick a resume supersedes reads one cancellation line; a resume's own
/// superseded switch gives up silently.
#[tokio::test]
async fn a_superseded_model_pick_says_it_was_cancelled_but_a_resume_says_nothing() {
    let mut h = Harness::with_offline_zen(vec![]).await;
    let saved_b = hrdr_app::SessionState {
        name: "b".into(),
        cwd: h.app.current_cwd(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![hrdr_agent::Message::user("resume b")],
        ..Default::default()
    };
    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app
        .apply_model_choice_for_test("zen", "kimi-k2", Some(200_000));
    h.app.auto_resume_state(saved_b, "resume-b".to_string());
    drop(guard);

    h.wait_for(
        "the superseded pick's line",
        |m| matches!(m, TurnMsg::System(t) if t.contains("cancelled by a newer resume")),
    )
    .await;
    let a = h.app.agent.lock().await;
    assert_eq!(
        a.model_ref().to_string(),
        "local://test-model",
        "the superseded pick landed on the resumed session"
    );

    let mut h = Harness::with_offline_zen(vec![]).await;
    let cwd = h.app.current_cwd();
    let mk = |marker: &str| hrdr_app::SessionState {
        name: marker.into(),
        cwd: cwd.clone(),
        model: "zen://kimi-k2".parse().unwrap(),
        base_url: OFFLINE_ENDPOINT.to_string(),
        messages: vec![hrdr_agent::Message::user(marker)],
        usage: hrdr_app::SessionUsage {
            context_window: Some(200_000),
            ..Default::default()
        },
        ..Default::default()
    };
    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app
        .auto_resume_state(mk("resume a"), "resume-a".to_string());
    h.app
        .auto_resume_state(mk("resume b"), "resume-b".to_string());
    drop(guard);
    h.wait_for("the second resume's switch", |m| {
        matches!(
            m,
            TurnMsg::SwitchComplete(_, _, completion) if completion.succeeded
        )
    })
    .await;
    let toasts: Vec<String> = h.app.toasts.history().map(|t| t.display_body()).collect();
    assert!(
        !toasts.iter().any(|t| t.contains("cancelled")),
        "a superseded resume's switch spoke to the user: {toasts:?}"
    );
}

/// A resume while an interactive switch is paused inside its pre-adoption
/// compaction supersedes that switch: the old pick is not adopted or reported,
/// and the resumed session stays on its own model.
#[tokio::test]
async fn a_resume_during_a_compacting_switch_stays_on_its_own_model() {
    let _data_home = isolated_data_home();
    let held = HeldEndpoint::start(false, true).await;
    let mut h = held_endpoint_harness(&held, "held", "held://test-model", true).await;
    {
        let mut a = h.app.agent.lock().await;
        a.set_messages(long_switch_history());
    }
    h.app
        .apply_model_choice_for_test("held", "other-model", Some(COMPACTING_SWITCH_WINDOW));
    held.await_chat_request().await;
    assert!(
        h.app.agent.try_lock().is_none(),
        "the switch holds the agent lock while compacting"
    );

    let saved_b = hrdr_app::SessionState {
        name: "b".into(),
        cwd: h.app.current_cwd(),
        model: "held://test-model".parse().unwrap(),
        base_url: held.url.clone(),
        messages: vec![hrdr_agent::Message::user("resume b")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(1000),
            ..Default::default()
        },
        ..Default::default()
    };
    h.app.auto_resume_state(saved_b, "resume-b".to_string());
    held.release_chat();
    let completion = h.await_switch_completion().await;
    assert!(
        !completion.succeeded && !completion.usage_emitted,
        "the superseded switch reported usage despite dropping its events: {completion:?}"
    );

    let a = h.app.agent.lock().await;
    assert_eq!(
        a.model_ref().to_string(),
        "held://test-model",
        "the superseded pick adopted the old conversation's target on the resumed session"
    );
    assert!(
        a.messages_owned()
            .iter()
            .any(|m| m.content.as_deref() == Some("resume b")),
        "the resume's history is missing: {:?}",
        a.messages_owned()
    );
    drop(a);
    assert_eq!(
        h.app.state().model.to_string(),
        "held://test-model",
        "the status bar shows the resumed session's model"
    );
}

/// A resume while an interactive switch is paused in its context-window probe
/// supersedes it: the switch posts no identity for the old target and the
/// resumed session stays on its own model.
#[tokio::test]
async fn a_resume_during_a_switch_probe_stays_on_its_own_model() {
    let _data_home = isolated_data_home();
    let held = HeldEndpoint::start(true, false).await;
    let mut h = held_endpoint_harness(&held, "held", "held://test-model", false).await;
    h.app
        .apply_model_choice_for_test("held", "other-model", None);
    held.await_models_request().await;
    assert!(
        h.app.agent.try_lock().is_none(),
        "the switch holds the agent lock while probing"
    );

    let saved_b = hrdr_app::SessionState {
        name: "b".into(),
        cwd: h.app.current_cwd(),
        model: "held://test-model".parse().unwrap(),
        base_url: held.url.clone(),
        messages: vec![hrdr_agent::Message::user("resume b")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(1000),
            ..Default::default()
        },
        ..Default::default()
    };
    h.app.auto_resume_state(saved_b, "resume-b".to_string());
    held.release_models();

    h.wait_for("the resumed session's switch", |m| {
        matches!(m, TurnMsg::SwitchComplete(..))
    })
    .await;

    let a = h.app.agent.lock().await;
    assert_eq!(
        a.model_ref().to_string(),
        "held://test-model",
        "the superseded probe left the agent on the old target"
    );
    assert!(
        a.messages_owned()
            .iter()
            .any(|m| m.content.as_deref() == Some("resume b")),
        "the resume's history is missing: {:?}",
        a.messages_owned()
    );
    drop(a);
    assert_eq!(
        h.app.state().model.to_string(),
        "held://test-model",
        "the status bar shows the resumed session's model"
    );
}

/// `/cwd /x` then a resume into /b while the lock is held: the older `/cwd`
/// neither lands after the resume nor reports a stale `cwd → /x` toast, and
/// its `set_cwd` does not clear the resumed session's ACP binding.
#[tokio::test]
async fn a_cwd_change_before_a_resume_does_not_land_or_report_after_it() {
    let mut h = Harness::new(vec![]).await;
    let x = tempfile::tempdir().unwrap();
    let x = hrdr_tools::canonical_cwd(x.path()).unwrap();
    let b = tempfile::tempdir().unwrap();
    let b = hrdr_tools::canonical_cwd(b.path()).unwrap();
    hrdr_agent::trust::trust(&x, true).expect("trust the /cwd target");
    hrdr_agent::trust::trust(&b, true).expect("trust the resume target");
    let binding = hrdr_agent::PersistedAcpSession {
        provider: "local".to_string(),
        session_id: "resume-b-binding".to_string(),
        reported_cost: Default::default(),
    };
    let saved_b = hrdr_app::SessionState {
        name: "b".into(),
        cwd: b.display().to_string(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![hrdr_agent::Message::user("resume b")],
        acp_session: Some(binding.clone()),
        ..Default::default()
    };

    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.type_str(&format!("/cwd {}", x.display()));
    h.press(KeyCode::Enter);
    h.app
        .apply_session("resume-b".to_string(), hrdr_app::Session::new(saved_b));
    drop(guard);
    // Let the spawned drain apply whatever is pending and post its report, then
    // pump the turn channel through the UI loop as the real event loop would.
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    h.pump().await;

    let a = h.app.agent.lock().await;
    assert_eq!(
        a.cwd(),
        b,
        "the older /cwd landed after the resume and moved the agent away"
    );
    assert_eq!(
        a.acp_session_binding(),
        Some(binding),
        "the older /cwd cleared the resumed session's ACP binding"
    );
    drop(a);
    let stale = format!("cwd → {}", hrdr_tools::display_path(&x, true));
    let toasts: Vec<String> = h.app.toasts.history().map(|t| t.display_body()).collect();
    assert!(
        !toasts.iter().any(|t| t.contains(&stale)),
        "a stale `{stale}` toast landed after the resume moved to {}: {toasts:?}",
        b.display()
    );
}

/// `/new` while a resume handover is pending discards it; draining the pending
/// queue (taking the lock) finds nothing of the old session.
#[tokio::test]
async fn new_while_a_resume_handover_is_pending_leaves_nothing_of_the_old_session() {
    let mut h = Harness::new(vec![]).await;
    assert!(
        h.app
            .with_agent(|a| a.set_messages(vec![hrdr_agent::Message::user(
                "stale session message"
            )]))
            .is_some(),
        "the seed must land, or the clear has nothing observable to remove"
    );
    let saved = hrdr_app::SessionState {
        name: "Resumed".into(),
        cwd: h.app.current_cwd(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("pending resumed message"),
        ],
        transcript: vec![Entry::user("pending resumed message")],
        ..Default::default()
    };

    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app.auto_resume_state(saved, "resumed".to_string());
    h.type_str("/new");
    h.press(KeyCode::Enter);
    drop(guard);

    let a = h.app.agent.lock().await;
    let contents: Vec<String> = a
        .messages_owned()
        .iter()
        .filter_map(|m| m.content.clone())
        .collect();
    assert!(
        !contents.iter().any(|c| c == "pending resumed message"),
        "/new kept the pending resume's history: {contents:?}"
    );
    assert!(
        !contents.iter().any(|c| c == "stale session message"),
        "/new did not clear the old conversation: {contents:?}"
    );
}

/// A resumed session's crons are armed even when the resume lands while the
/// agent lock is held.
#[tokio::test]
async fn a_resume_under_a_busy_lock_arms_restored_crons() {
    let mut h = Harness::new(vec![]).await;
    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![hrdr_agent::Message::user("earlier")],
        crons: vec![hrdr_agent::Cron {
            id: 7,
            schedule: "0 0 1 1 *".to_string(),
            content: "yearly review".to_string(),
        }],
        ..Default::default()
    };

    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app.auto_resume_state(saved, "cron-resume".to_string());
    drop(guard);

    let a = h.app.agent.lock().await;
    assert!(
        a.armed_crons_for_test().contains(&7),
        "the resumed cron was not armed: {:?}",
        a.armed_crons_for_test()
    );
}

/// A resumed session's remote ACP binding is set even when the resume lands
/// while the agent lock is held.
#[tokio::test]
async fn a_resume_under_a_busy_lock_sets_the_acp_session_binding() {
    let mut h = Harness::new(vec![]).await;
    let binding = hrdr_agent::PersistedAcpSession {
        provider: "local".to_string(),
        session_id: "remote-session-42".to_string(),
        reported_cost: Default::default(),
    };
    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![hrdr_agent::Message::user("earlier")],
        acp_session: Some(binding.clone()),
        ..Default::default()
    };
    assert_eq!(
        binding.provider,
        h.app.state().model.provider().as_str(),
        "the handover's provider filter must keep this binding"
    );

    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app.auto_resume_state(saved, "acp-resume".to_string());
    drop(guard);

    let a = h.app.agent.lock().await;
    assert!(
        a.acp_session_binding().is_some(),
        "the resumed ACP session binding is there"
    );
    assert_eq!(
        a.acp_session_binding(),
        Some(binding),
        "the resumed ACP session binding was not set"
    );
}

/// A resume that moves the working directory carries the `set_cwd` through the
/// pending handover when the agent lock is busy.
#[tokio::test]
async fn a_resume_under_a_busy_lock_moves_the_agents_cwd() {
    let mut h = Harness::new(vec![]).await;
    let target = tempfile::tempdir().unwrap();
    hrdr_agent::trust::trust(target.path(), true).expect("trust the target directory");
    let saved = hrdr_app::SessionState {
        cwd: target.path().display().to_string(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![hrdr_agent::Message::user("earlier")],
        ..Default::default()
    };

    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app
        .apply_session("cwd-resume".to_string(), hrdr_app::Session::new(saved));
    drop(guard);

    let a = h.app.agent.lock().await;
    assert_eq!(
        a.cwd(),
        target.path(),
        "the resumed session's cwd was not handed to the agent"
    );
}

/// A resume that lands while `spawn_connect_mcp` still holds the agent lock must
/// reach the first request: the model sees the resumed history and the MCP
/// server's tool, and the session file holds both the old and the new messages.
#[tokio::test]
async fn auto_resume_while_mcp_connects_reaches_the_first_request_and_the_file() {
    let _data_home = isolated_data_home();
    let mcp = GatedMcpServer::start().await;
    let mcp_url = mcp.url.clone();
    let mut h = Harness::build_with(
        vec![MockReply::Text("resumed answer".into())],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        move |cfg| {
            cfg.mcp.push(hrdr_agent::McpServerConfig {
                name: "gate".to_string(),
                command: None,
                args: Vec::new(),
                env: std::collections::HashMap::new(),
                url: Some(mcp_url),
                transport: None,
                headers: std::collections::HashMap::new(),
                disabled: false,
            });
        },
    )
    .await;

    let saved = hrdr_app::SessionState {
        name: "Resume Target".into(),
        cwd: h.app.current_cwd(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("earlier question"),
            hrdr_agent::Message::assistant("earlier answer"),
        ],
        transcript: vec![Entry::user("earlier question")],
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&saved, true).unwrap().unwrap();
    let saved_id = outcome.id.clone();
    drop(outcome);
    let cwd = h.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &saved_id);

    h.app.spawn_connect_mcp();
    mcp.await_initialize().await;

    // The MCP handshake is holding the agent lock while auto-resume lands.
    h.app.auto_resume_state(saved, saved_id.clone());

    // Submit before releasing the server: the turn starts and waits for the
    // connection, so its first request must still carry the resumed history
    // and the server's tool.
    h.type_str("new question");
    h.press(KeyCode::Enter);
    assert!(
        h.app.running(),
        "the turn started and is waiting for the MCP connection"
    );
    mcp.release();
    h.pump().await;
    h.save_drain().await;

    let body = h
        ._mock
        .bodies()
        .last()
        .expect("the model received a request")
        .clone();
    assert!(
        body.contains("earlier question"),
        "the request lost the resumed history: {body}"
    );
    assert!(
        body.contains("new question"),
        "the request lost the new prompt: {body}"
    );
    assert!(
        body.contains("gate_probe"),
        "the request did not list the MCP server's tool: {body}"
    );

    let file = hrdr_app::Session::load_path(&path, true).unwrap();
    let contents: Vec<String> = file
        .state
        .messages
        .iter()
        .filter_map(|m| m.content.clone())
        .collect();
    assert!(
        contents.iter().any(|c| c == "earlier question"),
        "the file lost the resumed question: {contents:?}"
    );
    assert!(
        contents.iter().any(|c| c == "earlier answer"),
        "the file lost the resumed answer: {contents:?}"
    );
    assert!(
        contents.iter().any(|c| c.contains("new question")),
        "the file lost the new prompt: {contents:?}"
    );
}

/// A newer resume that brings no working directory of its own must not lose the
/// one the previous resume moved the agent to: the cwd belongs to the process.
#[tokio::test]
async fn a_newer_resume_without_a_cwd_keeps_the_previous_resumes_cwd() {
    let mut h = Harness::new(vec![]).await;
    let dir_a = tempfile::tempdir().unwrap();
    hrdr_agent::trust::trust(dir_a.path(), true).expect("trust the target directory");
    let mk = |name: &str| hrdr_app::SessionState {
        name: name.to_string(),
        cwd: dir_a.path().display().to_string(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![hrdr_agent::Message::user(name)],
        ..Default::default()
    };
    let saved_a = mk("first resume");
    let saved_b = mk("second resume");

    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app
        .apply_session("session-a".to_string(), hrdr_app::Session::new(saved_a));
    h.app
        .apply_session("session-b".to_string(), hrdr_app::Session::new(saved_b));
    drop(guard);

    let a = h.app.agent.lock().await;
    assert_eq!(
        a.cwd(),
        dir_a.path(),
        "the second resume dropped the cwd the first one brought"
    );
}

/// `/new` after a resume moved the working directory keeps that directory: the
/// clear replaces the conversation, not the process's folder.
#[tokio::test]
async fn new_after_a_pending_resume_keeps_the_resumes_cwd() {
    let mut h = Harness::new(vec![]).await;
    let dir_a = tempfile::tempdir().unwrap();
    hrdr_agent::trust::trust(dir_a.path(), true).expect("trust the target directory");
    let saved = hrdr_app::SessionState {
        cwd: dir_a.path().display().to_string(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![hrdr_agent::Message::user("resumed")],
        ..Default::default()
    };

    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app
        .apply_session("session-a".to_string(), hrdr_app::Session::new(saved));
    h.type_str("/new");
    h.press(KeyCode::Enter);
    drop(guard);

    let a = h.app.agent.lock().await;
    assert_eq!(
        a.cwd(),
        dir_a.path(),
        "/new dropped the pending resume's cwd"
    );
}

/// `/cwd` followed by `/new` while the lock is busy keeps the folder: the cwd
/// is a process property, not part of the conversation `/new` clears.
#[tokio::test]
async fn new_after_a_pending_cwd_change_keeps_the_new_cwd() {
    let mut h = Harness::new(vec![]).await;
    let target = tempfile::tempdir().unwrap();
    hrdr_agent::trust::trust(target.path(), true).expect("trust the target directory");

    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.type_str(&format!("/cwd {}", target.path().display()));
    h.press(KeyCode::Enter);
    h.type_str("/new");
    h.press(KeyCode::Enter);
    drop(guard);

    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    let a = h.app.agent.lock().await;
    assert_eq!(
        a.cwd(),
        hrdr_tools::canonical_cwd(target.path()).unwrap(),
        "/new dropped the /cwd the user gave before it"
    );
}

/// `/init` cancelled and then a resume supersedes the hidden note: the note
/// belonged to the old conversation and never reaches the resumed one.
#[tokio::test]
async fn a_hidden_note_from_a_cancelled_init_does_not_reach_the_resumed_session() {
    let mut h = Harness::new(vec![]).await;
    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![hrdr_agent::Message::user("resumed conversation")],
        ..Default::default()
    };

    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.type_str("/init");
    h.press(KeyCode::Enter);
    // The first Esc arms the interrupt; the second cancels the hidden turn.
    h.press(KeyCode::Esc);
    h.press(KeyCode::Esc);
    assert!(
        !h.app.running(),
        "the /init turn must be cancelled before the resume"
    );
    h.app
        .apply_session("resume-b".to_string(), hrdr_app::Session::new(saved));
    drop(guard);
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }

    let a = h.app.agent.lock().await;
    let contents: Vec<String> = a
        .messages_owned()
        .iter()
        .filter_map(|m| m.content.clone())
        .collect();
    assert!(
        !contents.iter().any(|c| c.contains(hrdr_app::INIT_PROMPT)),
        "the cancelled /init note reached the resumed conversation: {contents:?}"
    );
    assert!(
        contents.iter().any(|c| c == "resumed conversation"),
        "the resumed history is missing: {contents:?}"
    );
}

/// The note of a cancelled `!command` belongs to the conversation it was run
/// in; a resume that supersedes it never lands the note on the new history.
#[tokio::test]
async fn a_cancelled_user_command_note_does_not_reach_the_resumed_session() {
    let mut h = Harness::new(vec![]).await;
    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![hrdr_agent::Message::user("resumed conversation")],
        ..Default::default()
    };
    h.app.user_shell = Some(super::super::UserShell {
        bg_id: 42,
        command: "echo cancelled".to_string(),
    });
    *h.app.background_tasks.lock().unwrap() = vec![hrdr_tools::BackgroundTask {
        id: 42,
        label: "shell: echo cancelled".to_string(),
        done: false,
        cancelled: false,
        ..Default::default()
    }];

    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    let _ = h.app.cancel_user_shell();
    h.app
        .apply_session("resume-b".to_string(), hrdr_app::Session::new(saved));
    drop(guard);
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }

    let a = h.app.agent.lock().await;
    let contents: Vec<String> = a
        .messages_owned()
        .iter()
        .filter_map(|m| m.content.clone())
        .collect();
    assert!(
        !contents
            .iter()
            .any(|c| c.contains("I ran `echo cancelled`")),
        "the cancelled !command note reached the resumed conversation: {contents:?}"
    );
    assert!(
        contents.iter().any(|c| c == "resumed conversation"),
        "the resumed history is missing: {contents:?}"
    );
}

/// `/new` then resume B keeps B's messages, session id and full spend (with its
/// partial flag): the queued clear must not reset what the resume seeded.
#[tokio::test]
async fn new_then_a_resume_keeps_the_resumed_sessions_spend() {
    let mut h = Harness::new(vec![]).await;
    let saved_b = hrdr_app::SessionState {
        name: "resume b".into(),
        cwd: h.app.current_cwd(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("resume b message"),
        ],
        usage: hrdr_app::SessionUsage {
            cost_usd: 3.25,
            cost_partial: true,
            ..Default::default()
        },
        ..Default::default()
    };

    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.type_str("/new");
    h.press(KeyCode::Enter);
    h.app.auto_resume_state(saved_b, "resumed-b-id".to_string());
    drop(guard);

    let a = h.app.agent.lock().await;
    let contents: Vec<String> = a
        .messages_owned()
        .iter()
        .filter_map(|m| m.content.clone())
        .collect();
    assert!(
        contents.iter().any(|c| c == "resume b message"),
        "the resumed history was lost: {contents:?}"
    );
    assert_eq!(a.session_id(), "resumed-b-id", "the resumed id was lost");
    assert_eq!(
        a.session_cost(),
        3.25,
        "the queued /new clear zeroed the resumed session's spend"
    );
    assert!(
        a.session_cost_partial(),
        "the queued /new clear dropped the resumed session's partial flag"
    );
}

/// A session file whose saved total is negative is cleaned when resumed: what
/// `/cost` reads is 0 and marked partial, not the corrupt figure.
#[tokio::test]
async fn resuming_a_session_file_with_a_negative_cost_reads_zero_and_partial() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let saved = hrdr_app::SessionState {
        name: "negative cost".into(),
        cwd: h.app.current_cwd(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![hrdr_agent::Message::user("resumed with a corrupt cost")],
        usage: hrdr_app::SessionUsage {
            cost_usd: -5.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&saved, true).unwrap().unwrap();
    let id = outcome.id.clone();
    drop(outcome);
    let path = hrdr_app::session_file_path(&h.app.current_cwd(), &id);
    h.app.resume_locked_path(id, &path);

    let usage = &h.app.state().usage;
    assert_eq!(usage.cost_usd, 0.0, "a negative saved total is not trusted");
    assert!(usage.cost_partial, "and the total is marked partial");
    let agent = h.app.agent.lock().await;
    assert_eq!(agent.session_cost(), 0.0);
    assert!(agent.session_cost_partial());
}

/// Resume A (another model), then resume B (the launch model): B starts no
/// switch, and A's older switch must not land after B is on screen.
#[tokio::test]
async fn a_resume_superseded_by_a_second_resume_never_switches_the_model() {
    let mut h = Harness::with_offline_zen(vec![]).await;
    let saved_a = hrdr_app::SessionState {
        name: "a".into(),
        cwd: h.app.current_cwd(),
        model: "local://other-model".parse().unwrap(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![hrdr_agent::Message::user("resume a")],
        ..Default::default()
    };
    let saved_b = hrdr_app::SessionState {
        name: "b".into(),
        cwd: h.app.current_cwd(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![hrdr_agent::Message::user("resume b")],
        ..Default::default()
    };

    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app.auto_resume_state(saved_a, "resume-a".to_string());
    h.app.auto_resume_state(saved_b, "resume-b".to_string());
    drop(guard);
    h.wait_for("the resumed session's switch", |m| {
        matches!(m, TurnMsg::SwitchComplete(..))
    })
    .await;

    let a = h.app.agent.lock().await;
    assert_eq!(
        a.model_ref().to_string(),
        "local://test-model",
        "the superseded resume's switch landed on the resumed session"
    );
}

/// The precondition of the two compaction tests: the same switch without a
/// resume really does compact the long history and land on its target.
#[tokio::test]
async fn a_switch_to_a_window_the_compacted_history_fits_lands() {
    let _data_home = isolated_data_home();
    let held = HeldEndpoint::start(false, true).await;
    let mut h = held_endpoint_harness(&held, "held", "held://test-model", true).await;
    {
        let mut a = h.app.agent.lock().await;
        a.set_messages(long_switch_history());
    }
    h.app
        .apply_model_choice_for_test("held", "other-model", Some(COMPACTING_SWITCH_WINDOW));
    held.await_chat_request().await;
    assert!(
        h.app.agent.try_lock().is_none(),
        "the switch holds the agent lock while compacting"
    );
    held.release_chat();
    let completion = h.await_switch_completion().await;
    assert!(
        completion.succeeded,
        "the same switch lands without a resume: {completion:?}"
    );
    let a = h.app.agent.lock().await;
    assert_eq!(a.model_ref().to_string(), "held://other-model");
}

/// A fork requested while the main agent compacts is refused before it mints a
/// copy or releases the current session's open-lock.
#[tokio::test]
async fn a_fork_during_a_compaction_creates_no_file_and_keeps_the_lock() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let cwd = h.app.current_cwd();
    let mk = |name: &str, marker: &str| hrdr_app::SessionState {
        name: name.to_string(),
        cwd: cwd.clone(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![hrdr_agent::Message::user(marker)],
        ..Default::default()
    };
    let source = hrdr_app::save_session(&mk("Source", "source message"), true)
        .unwrap()
        .unwrap();
    let source_id = source.id.clone();
    let _other = source.open_lock.expect("source is held elsewhere");
    let source_path = hrdr_app::session_file_path(&cwd, &source_id);

    let current = hrdr_app::save_session(&mk("Current", "current message"), true)
        .unwrap()
        .unwrap();
    let current_id = current.id.clone();
    h.app.state_mut().id = Some(current_id.clone());
    h.app.active_lock = Some(current.open_lock.expect("current lock taken"));
    h.app
        .registry
        .update(hrdr_agent::MAIN_KEY, |e| e.compacting = true);

    let before: Vec<String> = hrdr_app::list_sessions(true)
        .into_iter()
        .map(|s| s.id)
        .collect();
    h.app.fork_session(source_id.clone(), &source_path);
    let after: Vec<String> = hrdr_app::list_sessions(true)
        .into_iter()
        .map(|s| s.id)
        .collect();

    assert_eq!(
        after, before,
        "a fork during a compaction created a session file"
    );
    assert_eq!(
        h.app.state().id.as_deref(),
        Some(current_id.as_str()),
        "the current session was replaced"
    );
    assert!(
        h.app.active_lock.is_some(),
        "the current session lost its open-lock"
    );
    let current_path = hrdr_app::session_file_path(&cwd, &current_id);
    assert!(
        matches!(
            hrdr_app::Session::open_path(&current_path, true),
            Err(hrdr_app::OpenError::Busy { .. })
        ),
        "the current session is no longer locked"
    );
    let toasts: Vec<String> = h.app.toasts.history().map(|t| t.display_body()).collect();
    assert!(
        toasts.iter().any(|t| t.contains(&hrdr_app::busy_generic())),
        "the user was not told why: {toasts:?}"
    );
}

/// `/new` while a pick compacts keeps the picked identity but drops the old
/// conversation's compaction report and usage events from the empty session.
#[tokio::test]
async fn new_while_a_pick_compacts_kicks_the_old_context_off_the_empty_session() {
    let _data_home = isolated_data_home();
    let held = HeldEndpoint::start(false, true).await;
    let mut h = held_endpoint_harness(&held, "held", "held://test-model", true).await;
    {
        let mut a = h.app.agent.lock().await;
        a.set_messages(long_switch_history());
    }
    h.app
        .apply_model_choice_for_test("held", "other-model", Some(COMPACTING_SWITCH_WINDOW));
    held.await_chat_request().await;
    h.type_str("/new");
    h.press(KeyCode::Enter);
    held.release_chat();
    let completion = h.await_switch_completion().await;
    assert!(
        completion.succeeded,
        "the identity is still kept after /new: {completion:?}"
    );

    let a = h.app.agent.lock().await;
    assert_eq!(a.model_ref().to_string(), "held://other-model");
    assert!(
        a.messages_owned()
            .iter()
            .all(|m| m.role != hrdr_agent::MessageRole::User),
        "/new left the old conversation's message: {:?}",
        a.messages_owned()
    );
    drop(a);
    assert_eq!(h.app.state().model.to_string(), "held://other-model");
    assert_eq!(
        h.app.state().usage.last(),
        None,
        "the old conversation's context size landed on the empty session"
    );
    assert_eq!(h.app.state().usage.tokens_in, 0);
    assert_eq!(h.app.state().usage.tokens_out, 0);
}

/// A resume onto the identity the agent already runs on still probes when its
/// context window is unknown; the saved fallback is not a window to trust.
#[tokio::test]
async fn a_same_identity_resume_with_an_unknown_window_probes_the_endpoint() {
    let _data_home = isolated_data_home();
    let mut h = Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, |cfg| {
        let url = cfg.base_url.clone();
        cfg.context_window = None;
        cfg.providers.insert(
            "local".to_string(),
            hrdr_agent::ProviderConfig {
                base_url: url,
                remote: Some(false),
                ..Default::default()
            },
        );
    })
    .await;
    h.app.agent.lock().await.set_context_window(None);
    h.app.state_mut().usage.context_window = None;
    h.app.adoption_switch = Some(999);
    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![hrdr_agent::Message::user("resume same model")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(777),
            ..Default::default()
        },
        ..Default::default()
    };
    h.app.auto_resume_state(saved, "same-model".to_string());
    let completion = h.await_switch_completion().await;
    assert!(completion.succeeded, "{completion:?}");

    let window = h.app.agent.lock().await.context_window();
    assert_eq!(
        window,
        Some(MOCK_CONTEXT_WINDOW),
        "the endpoint was probed instead of trusting the saved window"
    );
    h.app.sync_panes();
    assert_eq!(
        h.app.state().usage.context_window,
        Some(MOCK_CONTEXT_WINDOW)
    );
}

/// A resume onto a model another switch is still settling starts its own
/// switch instead of trusting the registry entry that switch has not reached.
#[tokio::test]
async fn a_resume_behind_an_unsettled_pick_starts_its_own_switch() {
    let _data_home = isolated_data_home();
    let held = HeldEndpoint::start(true, false).await;
    let mut h = held_endpoint_harness(&held, "zen", "local://test-model", true).await;
    h.app.apply_model_choice_for_test("zen", "kimi-k2", None);
    held.await_models_request().await;
    assert!(
        h.app.agent.try_lock().is_none(),
        "the pick holds the lock while probing after adoption"
    );
    let saved_b = hrdr_app::SessionState {
        name: "b".into(),
        cwd: h.app.current_cwd(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![hrdr_agent::Message::user("resume b")],
        ..Default::default()
    };
    h.app.auto_resume_state(saved_b, "resume-b".to_string());
    held.release_models();
    h.wait_for("a switch completion", |m| {
        matches!(m, TurnMsg::SwitchComplete(..))
    })
    .await;

    let a = h.app.agent.lock().await;
    assert_eq!(
        a.model_ref().to_string(),
        "local://test-model",
        "the resume started no switch behind the unsettled pick"
    );
    assert!(
        a.messages_owned()
            .iter()
            .any(|m| m.content.as_deref() == Some("resume b")),
        "the resumed history is missing: {:?}",
        a.messages_owned()
    );
}

/// A prompt submitted while a resume's model switch waits for the held lock
/// reaches the model only after the switch, so the first request goes to the
/// resumed provider's model.
#[tokio::test]
async fn a_prompt_after_a_resume_waits_for_its_model_switch() {
    let mut h = Harness::build_with(
        vec![MockReply::Text("ok".into())],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |cfg| {
            let url = cfg.base_url.clone();
            cfg.context_window = Some(200_000);
            cfg.providers.insert(
                "second".to_string(),
                hrdr_agent::ProviderConfig {
                    base_url: url,
                    remote: Some(false),
                    ..Default::default()
                },
            );
        },
    )
    .await;
    let saved = hrdr_app::SessionState {
        name: "second".into(),
        cwd: h.app.current_cwd(),
        model: "second://model-b".parse().unwrap(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![hrdr_agent::Message::user("earlier")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(200_000),
            ..Default::default()
        },
        ..Default::default()
    };
    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app.auto_resume_state(saved, "resumed-second".to_string());
    h.type_str("hello");
    h.press(KeyCode::Enter);
    assert!(
        h.app.running(),
        "the prompt started a turn waiting on the held lock"
    );
    drop(guard);
    h.pump().await;

    let bodies = h._mock.bodies();
    let first = bodies.first().expect("the model received the turn");
    let parsed: serde_json::Value = serde_json::from_str(first).unwrap();
    assert_eq!(
        parsed["model"], "model-b",
        "the first request after the resume went to another model: {first}"
    );
}

/// A resume while a live sub-agent's pane is on screen switches the session's
/// main agent, not the sub-agent the reader happens to be looking at, and the
/// sub-agent keeps its own model and history.
#[tokio::test]
async fn resuming_with_a_sub_agent_pane_focused_switches_the_main_agent() {
    let mut h = Harness::with_offline_zen(vec![]).await;
    let sub = hrdr_agent::Agent::new(hrdr_agent::AgentConfig {
        model: "local://sub-agent-model".parse().unwrap(),
        ..Default::default()
    })
    .unwrap();
    let mut entry = subagent_entry(1, "call-1".to_string(), false);
    entry.agent = Some(hrdr_agent::AgentHandle::new(sub));
    h.app.registry.register(entry);
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(1));
    let sub_base_url_before = h
        .app
        .registry
        .with(|v| v.iter().find(|e| e.key == 1).map(|e| e.base_url.clone()));

    let saved = hrdr_app::SessionState {
        name: "resumed".into(),
        cwd: h.app.current_cwd(),
        model: "zen://kimi-k2".parse().unwrap(),
        base_url: OFFLINE_ENDPOINT.to_string(),
        messages: vec![hrdr_agent::Message::user("resumed for main")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(200_000),
            ..Default::default()
        },
        ..Default::default()
    };
    h.app
        .apply_session("resume-b".to_string(), hrdr_app::Session::new(saved));
    h.settle_switch().await;
    h.app.sync_panes();

    let sub_base_url_after = h
        .app
        .registry
        .with(|v| v.iter().find(|e| e.key == 1).map(|e| e.base_url.clone()));
    assert_eq!(
        sub_base_url_after, sub_base_url_before,
        "the focused sub-agent's endpoint was rewritten to the resumed provider's"
    );
    let main = h.app.agent.lock().await;
    assert_eq!(
        main.model_ref().to_string(),
        "zen://kimi-k2",
        "the main agent did not take the resumed model"
    );
    assert!(
        main.messages_owned()
            .iter()
            .any(|m| m.content.as_deref() == Some("resumed for main")),
        "the resumed history did not reach the main agent: {:?}",
        main.messages_owned()
    );
    let sub = h
        .app
        .agent_for(hrdr_app::PaneId(1))
        .expect("sub-agent handle");
    let sub = sub.lock().await;
    assert_eq!(
        sub.model_ref().to_string(),
        "local://sub-agent-model",
        "the focused sub-agent was switched instead of the main agent"
    );
    assert!(
        !sub.messages_owned()
            .iter()
            .any(|m| m.content.as_deref() == Some("resumed for main")),
        "the resumed history was pushed into the focused sub-agent: {:?}",
        sub.messages_owned()
    );
}

/// A resume while a view-only (restored) pane is on screen still switches the
/// session's main agent, and does not tell the user the provider is unusable.
#[tokio::test]
async fn resuming_with_a_view_only_pane_focused_switches_the_main_agent() {
    let mut h = Harness::with_offline_zen(vec![]).await;
    let key = h
        .app
        .registry
        .register_restored_run(
            hrdr_agent::PersistedSubagentRun {
                label: "explorer".to_string(),
                ..Default::default()
            },
            vec![hrdr_agent::Entry::assistant("restored history")],
            hrdr_agent::AgentUsage::default(),
        )
        .expect("a run this process never spawned restores");
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(key));

    let saved = hrdr_app::SessionState {
        name: "resumed".into(),
        cwd: h.app.current_cwd(),
        model: "zen://kimi-k2".parse().unwrap(),
        base_url: OFFLINE_ENDPOINT.to_string(),
        messages: vec![hrdr_agent::Message::user("resumed for main")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(200_000),
            ..Default::default()
        },
        ..Default::default()
    };
    h.app
        .apply_session("resume-b".to_string(), hrdr_app::Session::new(saved));
    assert!(
        h.app.adoption_switch.is_some(),
        "the resume started no switch from a view-only pane"
    );
    h.settle_switch().await;
    h.app.sync_panes();

    let main = h.app.agent.lock().await;
    assert_eq!(
        main.model_ref().to_string(),
        "zen://kimi-k2",
        "the main agent did not take the resumed model from a view-only pane"
    );
    assert!(
        main.messages_owned()
            .iter()
            .any(|m| m.content.as_deref() == Some("resumed for main")),
        "the resumed history did not reach the main agent: {:?}",
        main.messages_owned()
    );
    drop(main);
    let toasts: Vec<String> = h.app.toasts.history().map(|t| t.display_body()).collect();
    assert!(
        !toasts.iter().any(|t| t.contains("isn't usable here")),
        "the user was told the provider was unusable: {toasts:?}"
    );
}

/// Launch auto-resume lands through the same adoption: a focused sub-agent's
/// pane does not capture the resume's switch.
#[tokio::test]
async fn launch_auto_resume_with_a_sub_agent_pane_focused_switches_the_main_agent() {
    let mut h = Harness::with_offline_zen(vec![]).await;
    let sub = hrdr_agent::Agent::new(hrdr_agent::AgentConfig {
        model: "local://sub-agent-model".parse().unwrap(),
        ..Default::default()
    })
    .unwrap();
    let mut entry = subagent_entry(1, "call-1".to_string(), false);
    entry.agent = Some(hrdr_agent::AgentHandle::new(sub));
    h.app.registry.register(entry);
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(1));
    let sub_base_url_before = h
        .app
        .registry
        .with(|v| v.iter().find(|e| e.key == 1).map(|e| e.base_url.clone()));

    let saved = hrdr_app::SessionState {
        name: "resumed".into(),
        cwd: h.app.current_cwd(),
        model: "zen://kimi-k2".parse().unwrap(),
        base_url: OFFLINE_ENDPOINT.to_string(),
        messages: vec![hrdr_agent::Message::user("resumed for main")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(200_000),
            ..Default::default()
        },
        ..Default::default()
    };
    h.app.auto_resume_state(saved, "resume-b".to_string());
    h.settle_switch().await;
    h.app.sync_panes();

    let sub_base_url_after = h
        .app
        .registry
        .with(|v| v.iter().find(|e| e.key == 1).map(|e| e.base_url.clone()));
    assert_eq!(
        sub_base_url_after, sub_base_url_before,
        "the focused sub-agent's endpoint was rewritten to the resumed provider's"
    );
    let main = h.app.agent.lock().await;
    assert_eq!(
        main.model_ref().to_string(),
        "zen://kimi-k2",
        "the main agent did not take the resumed model"
    );
    let sub = h
        .app
        .agent_for(hrdr_app::PaneId(1))
        .expect("sub-agent handle");
    let sub = sub.lock().await;
    assert_eq!(
        sub.model_ref().to_string(),
        "local://sub-agent-model",
        "the focused sub-agent was switched instead of the main agent"
    );
}

/// A resume whose switch starts while a compaction is running is not a user
/// pick: it queues on the handle instead of being refused as an unusable
/// provider.
#[tokio::test]
async fn a_resume_switch_is_not_refused_while_a_compaction_is_running() {
    let mut h = Harness::with_offline_zen(vec![]).await;
    let saved = hrdr_app::SessionState {
        name: "resumed".into(),
        cwd: h.app.current_cwd(),
        model: "zen://kimi-k2".parse().unwrap(),
        base_url: OFFLINE_ENDPOINT.to_string(),
        messages: vec![hrdr_agent::Message::user("resumed for main")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(200_000),
            ..Default::default()
        },
        ..Default::default()
    };
    h.app
        .registry
        .update(hrdr_agent::MAIN_KEY, |e| e.compacting = true);
    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app.auto_resume_state(saved, "resume-b".to_string());
    h.app
        .registry
        .update(hrdr_agent::MAIN_KEY, |e| e.compacting = false);
    assert!(
        h.app.adoption_switch.is_some(),
        "the resume's own switch was refused during a compaction"
    );
    drop(guard);
    h.settle_switch().await;

    let main = h.app.agent.lock().await;
    assert_eq!(
        main.model_ref().to_string(),
        "zen://kimi-k2",
        "the resume's own switch was refused and never ran"
    );
    drop(main);
    let toasts: Vec<String> = h.app.toasts.history().map(|t| t.display_body()).collect();
    assert!(
        !toasts.iter().any(|t| t.contains("isn't usable here")),
        "the user was told the provider was unusable during a compaction: {toasts:?}"
    );
}

/// `/new` on a free lock, then a resume under a busy lock, then a charge while
/// the handover is pending: the handover must not put the resumed spend back
/// over the charge.
#[tokio::test]
async fn a_charge_after_a_resume_that_follows_a_new_survives_the_handover() {
    let mut h = Harness::new(vec![]).await;
    // `/new` on a free lock clears now and records that it did.
    h.type_str("/new");
    h.press(KeyCode::Enter);

    let saved = hrdr_app::SessionState {
        name: "resumed".into(),
        cwd: h.app.current_cwd(),
        model: h.app.state().model.clone(),
        base_url: h.app.state().base_url.clone(),
        messages: vec![hrdr_agent::Message::user("resumed")],
        usage: hrdr_app::SessionUsage {
            cost_usd: 3.25,
            cost_partial: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app.auto_resume_state(saved, "resume-b".to_string());
    // A call charged after the resume seeded the counter and before the busy
    // lock lets the handover land.
    h.app.registry.seed_session_spend(4.0, true);
    drop(guard);

    let a = h.app.agent.lock().await;
    assert_eq!(
        a.session_cost(),
        4.0,
        "the handover overwrote the charge made after the resume"
    );
    assert!(
        a.session_cost_partial(),
        "the charge's partial flag was lost"
    );
}
