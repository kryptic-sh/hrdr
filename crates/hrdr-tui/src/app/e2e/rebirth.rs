//! Rebirth end-to-end: the TUI hook and preconditions, the graceful exit that
//! saves and releases the session, the one-shot continuation marker, and the
//! explicit resume-by-id startup path. No test performs a real exec.

use super::*;
use hrdr_agent::messaging::{
    Messaging,
    SendStatus,
};
use hrdr_tools::local_ipc::{
    SessionDescriptor,
    UserDirectory,
};
use hrdr_tools::{
    RebirthReply,
    RebirthRequest,
};
use std::time::Duration;
use tokio::sync::oneshot;

/// A minimal app sharing one cwd and mock endpoint, for restart tests that
/// build a second process's `App` after the first drops its session lock.
#[cfg(unix)]
struct Fixture {
    app: App,
    rx: mpsc::Receiver<TurnMsg>,
    mock: MockServer,
    _tmp: tempfile::TempDir,
    _env: super::SharedDataHomeGuard,
}

#[cfg(unix)]
async fn fixture(replies: Vec<MockReply>) -> Fixture {
    let mock = MockServer::start(replies).await;
    let tmp = tempfile::tempdir().unwrap();
    let env = shared_data_home();
    let (app, rx) = app_for(tmp.path(), &mock.base_url);
    Fixture {
        app,
        rx,
        mock,
        _tmp: tmp,
        _env: env,
    }
}

fn app_for(cwd: &std::path::Path, base_url: &str) -> (App, mpsc::Receiver<TurnMsg>) {
    app_for_with_hub(cwd, base_url, hrdr_agent::HubConfig::default(), false)
}

/// Build an app with the given hub config. `defer_startup_io` builds it the way
/// `hrdr_tui::run` does, so startup auto-connect and auto-resume wait for
/// `spawn_auto_connect_hub` / `startup_command` instead of running inside
/// `App::new_with_options`.
fn app_for_with_hub(
    cwd: &std::path::Path,
    base_url: &str,
    hub: hrdr_agent::HubConfig,
    defer_startup_io: bool,
) -> (App, mpsc::Receiver<TurnMsg>) {
    let config = hrdr_agent::AgentConfig {
        base_url: base_url.to_string(),
        model: "local://test-model".parse().unwrap(),
        cwd: cwd.to_path_buf(),
        context_window: Some(1000),
        sandbox: hrdr_tools::SandboxMode::None,
        hub,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        glyph_mode: Some("unicode".to_string()),
        color: Some("always".to_string()),
        ..Default::default()
    };
    let mut app = App::new_with_options(
        config,
        ui,
        TEST_LOGO,
        false,
        defer_startup_io,
        test_clipboard,
    )
    .unwrap();
    let rx = app.rx.take().expect("fresh app has its receiver");
    (app, rx)
}

fn request(note: &str) -> (RebirthRequest, oneshot::Receiver<RebirthReply>) {
    let (tx, rx) = oneshot::channel();
    (
        RebirthRequest {
            note: note.to_string(),
            reply: tx,
        },
        rx,
    )
}

async fn await_ready_turn(h: &mut Harness, prompt: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            while let Ok(msg) = h.rx.try_recv() {
                h.app.on_turn_msg(msg);
            }
            let started = h.app.running()
                && user_entries(h).iter().any(|entry| entry == prompt)
                && h.app.registry.pending_humans(hrdr_agent::MAIN_KEY) == 0;
            if started {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the turn started and drained its opener");
}

/// Drain the turn channel until the app's turn settles.
#[cfg(unix)]
async fn pump_app(app: &mut App, rx: &mut mpsc::Receiver<TurnMsg>) {
    loop {
        while app.running() {
            match rx.recv().await {
                Some(msg) => app.on_turn_msg(msg),
                None => return,
            }
        }
        while let Ok(msg) = rx.try_recv() {
            app.on_turn_msg(msg);
        }
        if !app.running() {
            return;
        }
    }
}

/// Submit a startup line to `app` and wait for the turn to settle, handling the
/// asynchronous host submit acknowledgement.
#[cfg(unix)]
async fn submit_and_settle(app: &mut App, rx: &mut mpsc::Receiver<TurnMsg>, input: String) {
    let action = app.submit_input(input);
    assert!(matches!(action, Action::None));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        while let Ok(msg) = rx.try_recv() {
            app.on_turn_msg(msg);
        }
        if app.running() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the submitted turn never started"
        );
        tokio::select! {
            msg = rx.recv() => {
                if let Some(msg) = msg {
                    app.on_turn_msg(msg);
                }
            }
            () = tokio::time::sleep(Duration::from_millis(5)) => {}
        }
    }
    pump_app(app, rx).await;
}

fn save_session_with(
    cwd: &std::path::Path,
    id: &str,
    base_url: &str,
    user_message: &str,
    continuation: Option<&str>,
) {
    let state = hrdr_app::SessionState {
        id: Some(id.to_string()),
        name: format!("name-{id}"),
        cwd: cwd.to_string_lossy().into_owned(),
        model: "local://test-model".parse().unwrap(),
        base_url: base_url.to_string(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user(user_message),
            hrdr_agent::Message::assistant("earlier reply"),
        ],
        transcript: vec![Entry::user(user_message)],
        continuation: continuation.map(str::to_string),
        ..Default::default()
    };
    hrdr_app::save_session(&state, true).unwrap().unwrap();
}

#[tokio::test]
async fn tui_attaches_the_rebirth_hook_and_capability_and_keeps_them_through_force_jail() {
    let mut h = Harness::new(vec![]).await;
    assert!(
        h.app.registry.rebirth_hook().is_some(),
        "the registry holds the frontend's rebirth hook"
    );
    let agent = h.app.agent.lock().await;
    assert!(
        agent.tools().iter().any(|(name, _)| name == "rebirth"),
        "the interactive TUI's main agent registers the rebirth tool"
    );
    drop(agent);

    h.app.force_jail_agent().expect("force jail succeeds");
    assert!(
        h.app.registry.rebirth_hook().is_some(),
        "the rebuilt registry keeps the same hook"
    );
    let agent = h.app.agent.lock().await;
    assert!(
        !agent.tools().iter().any(|(name, _)| name == "rebirth"),
        "a jailed session's tool set has no rebirth (jail caps the tools)"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_rebirth_request_cancels_saves_and_returns_a_plan_then_releases_the_lock_on_drop() {
    let mut h = Harness::new(vec![MockReply::Silence]).await;
    h.type_str("work");
    h.press(KeyCode::Enter);
    await_ready_turn(&mut h, "work").await;
    let id = h.app.state().id.clone().expect("the turn reserved an id");
    assert!(h.app.running(), "the turn is in flight");

    let (request, reply_rx) = request("carry on after restart");
    let plan = h
        .app
        .handle_rebirth_request(request)
        .await
        .expect("an accepted rebirth returns its plan");
    assert_eq!(plan.session_id, id);
    assert_eq!(plan.note, "carry on after restart");
    assert!(matches!(
        reply_rx.await.expect("the reply was sent"),
        RebirthReply::Accepted
    ));
    assert!(!h.app.running(), "the in-flight turn was cancelled");
    assert!(
        !h.app.should_quit,
        "rebirth does not mark an ordinary quit before the outcome is returned"
    );

    let cwd = h.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &id);
    let saved = hrdr_app::Session::load_path(&path, true).expect("the session was saved");
    assert_eq!(
        saved.state.continuation.as_deref(),
        Some("carry on after restart"),
        "the continuation marker survived the graceful-exit save"
    );
    assert!(saved.state.clean_shutdown);
    assert!(!saved.state.turn_in_progress);

    assert!(
        matches!(
            hrdr_app::Session::open_path(&path, true),
            Err(hrdr_app::OpenError::Busy { .. })
        ),
        "the open-lock is still held while App is alive"
    );
    drop(h);
    let (_, lock) = hrdr_app::Session::open_path(&path, true)
        .expect("dropping App releases the session open-lock");
    drop(lock);
}

/// Windows has no exec relaunch, so any rebirth request must be refused with
/// the platform message before a save, continuation marker or turn cancel.
#[cfg(windows)]
#[tokio::test]
async fn a_rebirth_request_on_windows_refuses_without_side_effects() {
    let mut h = Harness::new(vec![MockReply::Silence]).await;
    h.type_str("work");
    h.press(KeyCode::Enter);
    await_ready_turn(&mut h, "work").await;
    h.save_drain().await;
    assert!(
        !h.app.save_in_flight && h.app.pending_save.is_none(),
        "the turn's own save landed before the request, so a later save would be the refusal's"
    );
    let id = h.app.state().id.clone().expect("the turn reserved an id");
    assert!(h.app.running(), "the turn is in flight");

    let (request, reply_rx) = request("carry on after restart");
    assert!(
        h.app.handle_rebirth_request(request).await.is_none(),
        "Windows refuses rebirth and returns no plan"
    );
    let RebirthReply::Refused { reason } = reply_rx.await.expect("refusal reply") else {
        panic!("expected a refusal, not acceptance");
    };
    assert!(
        reason.contains("rebirth is not supported on Windows yet"),
        "the refusal names the platform limit: {reason}"
    );
    assert!(h.app.running(), "the in-flight turn was not cancelled");
    assert!(
        !h.app.save_in_flight && h.app.pending_save.is_none(),
        "no save was started by the refused request"
    );
    assert_eq!(
        h.app.state().continuation,
        None,
        "no continuation marker was recorded"
    );
    assert_eq!(h.app.state().id.as_deref(), Some(id.as_str()));
    assert!(!h.app.should_quit, "the refusal does not quit the session");
}

#[cfg(unix)]
#[tokio::test]
async fn a_queued_user_prompt_refuses_rebirth_without_losing_it_to_the_composer() {
    let mut h = Harness::new(vec![MockReply::Silence]).await;
    h.type_str("first");
    h.press(KeyCode::Enter);
    await_ready_turn(&mut h, "first").await;

    h.type_str("queued prompt");
    h.press(KeyCode::Enter);
    assert_eq!(
        h.app.registry.pending_humans(hrdr_agent::MAIN_KEY),
        1,
        "the follow-up waits for the running turn"
    );
    assert_eq!(h.app.editor.content(), "", "the draft was submitted");

    let (request, reply_rx) = request("carry on");
    assert!(
        h.app.handle_rebirth_request(request).await.is_none(),
        "a queued user prompt refuses rebirth"
    );
    let RebirthReply::Refused { reason } = reply_rx.await.expect("refusal reply") else {
        panic!("expected a refusal, not acceptance");
    };
    assert!(
        reason.contains("1 queued user prompt"),
        "the refusal names the queued prompt: {reason}"
    );
    assert_eq!(
        h.app.registry.pending_humans(hrdr_agent::MAIN_KEY),
        1,
        "the refusal has no side effects: the prompt is still queued"
    );
    assert_eq!(
        h.app.editor.content(),
        "",
        "the prompt was not restored into the composer by a cancelled turn"
    );
    assert!(h.app.running(), "the running turn was not cancelled");
    assert_eq!(
        h.app.state().continuation,
        None,
        "no continuation marker was recorded"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_hub_attached_session_may_rebirth_and_the_hub_link_closes_on_exit() {
    let mut h = Harness::new(vec![]).await;
    h.submit("hello").await;
    let id = h.app.state().id.clone().expect("saved session id");
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    assert!(h.app.hub_client.is_some());

    let (request, reply_rx) = request("carry on");
    let plan = h
        .app
        .handle_rebirth_request(request)
        .await
        .expect("a hub-attached session may rebirth");
    assert_eq!(plan.session_id, id);
    assert!(matches!(
        reply_rx.await.expect("reply"),
        RebirthReply::Accepted
    ));
    assert!(
        matches!(
            h.app.hub_client.as_ref().map(|client| client.status()),
            Some(hrdr_agent::hub::HubConnectionStatus::Connected)
        ),
        "the hub link stays connected through the graceful exit and closes when App drops"
    );
    assert_eq!(h.app.state().continuation.as_deref(), Some("carry on"));

    drop(h);
    hub.wait_disconnected().await;
}

/// A relaunch after a hub-attached rebirth reconnects through the ordinary
/// startup auto-connect, registering the resumed session id.
#[tokio::test]
async fn a_relaunched_rebirth_session_auto_connects_to_the_hub() {
    let tmp = tempfile::tempdir().unwrap();
    let mock = MockServer::start(vec![]).await;
    let _env = shared_data_home();
    let cwd = tmp.path().to_path_buf();
    let id = "rebirth-hub-relaunch";
    save_session_with(
        &cwd,
        id,
        &mock.base_url,
        "original prompt",
        Some("continue once"),
    );

    let mut hub = TestHub::start().await;
    let (mut app, _rx) = app_for_with_hub(&cwd, &mock.base_url, hub.config(true), true);
    assert!(
        app.hub_client.is_none(),
        "deferred startup does not connect before spawn_auto_connect_hub"
    );
    let note = app.resume_rebirth_session(id).unwrap();
    assert_eq!(note.as_deref(), Some("continue once"));
    assert!(
        app.hub_client.is_none(),
        "resuming does not connect before the startup auto-connect runs"
    );
    app.spawn_auto_connect_hub();
    assert!(
        app.hub_client.is_some(),
        "the relaunched session auto-connects the hub"
    );
    hub.wait_registration(|reg| reg.session_id == id).await;
    assert_eq!(
        hub.registration_ids(),
        vec![id.to_string()],
        "the hub saw only the resumed session id"
    );

    drop(app);
    hub.wait_disconnected().await;
}

#[tokio::test]
async fn rebirth_preconditions_snapshot_reads_the_live_frontend_state() {
    let mut h = Harness::new(vec![]).await;
    h.app.state_mut().id = Some("persisted-session".to_string());

    let mut running = subagent_entry(7, "call-1".to_string(), true);
    running.bg_id = Some(3);
    let running_key = running.key;
    h.app.registry.register(running);
    let mut retained = subagent_entry(8, "call-2".to_string(), false);
    retained.bg_id = Some(4);
    h.app.registry.register(retained);

    push_background_command(&mut h, 9, "sleep 99", "");
    h.app.park_waitouts.begin();
    h.app.registry.enqueue(
        hrdr_agent::MAIN_KEY,
        hrdr_agent::Envelope::user(hrdr_agent::Steer::plain("queued human")),
    );
    h.app
        .registry
        .enqueue(hrdr_agent::MAIN_KEY, queued_peer("queued peer"));
    h.app.queue_compaction(None);
    h.app
        .registry
        .update(hrdr_agent::MAIN_KEY, |entry| entry.compacting = true);

    let pre = h.app.rebirth_preconditions();
    assert_eq!(pre.running_subagents, 1, "one live sub-agent is running");
    assert_eq!(
        pre.retained_subagents, 1,
        "one finished sub-agent is retained"
    );
    assert_eq!(
        pre.active_background, 1,
        "one background command is running"
    );
    assert_eq!(pre.parked_waitouts, 1, "one parked call is in flight");
    assert_eq!(pre.queued_user_prompts, 1);
    assert_eq!(pre.queued_peer_input, 1);
    assert_eq!(pre.held_commands, 1, "one /compact is held");
    assert!(!pre.composer_draft);
    assert_eq!(pre.pending_attachments, 0);
    assert_eq!(pre.stashed_drafts, 0);
    assert_eq!(pre.pane_drafts, 0);
    assert!(pre.compacting);
    assert_eq!(pre.session_id.as_deref(), Some("persisted-session"));

    // The snapshot follows the live state: releasing the running sub-agent moves
    // it to retained, and the parked call finishing clears its count.
    h.app.registry.update(running_key, |entry| {
        entry.running = false;
        entry.done = true;
    });
    h.app.park_waitouts.end();
    let after = h.app.rebirth_preconditions();
    assert_eq!(after.running_subagents, 0);
    assert_eq!(after.retained_subagents, 2);
    assert_eq!(after.parked_waitouts, 0);
}

#[cfg(unix)]
#[tokio::test]
async fn a_rebirth_save_failure_keeps_the_session_alive_and_reports_no_plan() {
    use hrdr_agent::hub::HubCommand;

    let mut h = Harness::new(vec![MockReply::Text("ready".into())]).await;
    h.submit("hi").await;
    h.save_drain().await;
    let id = h.app.state().id.clone().expect("session id");
    let mut hub = TestHub::start().await;
    connect_to_test_hub(&mut h, &mut hub).await;
    assert!(h.app.hub_client.is_some());
    let cwd = h.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &id);
    std::fs::remove_file(&path).expect("remove the session file");
    std::fs::create_dir(&path).expect("make saving fail: rename cannot replace a directory");

    let (request, reply_rx) = request("carry on");
    assert!(
        h.app.handle_rebirth_request(request).await.is_none(),
        "a failed save returns no plan"
    );
    assert!(matches!(
        reply_rx.await.expect("the tool got its reply"),
        RebirthReply::Accepted
    ));
    assert!(!h.app.should_quit, "the session stays alive");
    assert_eq!(
        h.app.state().continuation,
        None,
        "the armed marker is cleared when the save fails"
    );
    assert_eq!(h.app.state().id.as_deref(), Some(id.as_str()));
    assert!(
        h.app.hub_client.is_some(),
        "a failed rebirth does not disconnect the hub"
    );
    let req = hub.send(HubCommand::Prompt {
        text: "/status".to_string(),
    });
    let (ok, err) = pump_until_hub_ack(&mut h, &mut hub, &req).await;
    assert!(ok, "the hub link still serves commands: {err:?}");
    assert!(
        h.app.transcript().iter().any(|entry| {
            matches!(
                &entry.kind,
                EntryKind::System(text)
                    if text.contains("rebirth failed")
                        && text.contains("could not be saved")
            )
        }),
        "the failure is reported in the transcript"
    );
    assert!(
        !h.app.running() && h.app.turn_handle.is_none(),
        "the failed rebirth does not leave a ghost turn"
    );

    std::fs::remove_dir(&path).expect("restore the session path");
    h.app
        .save_on_graceful_exit()
        .await
        .expect("the live session can still save after the filesystem recovers");
}

#[tokio::test]
async fn the_continuation_marker_is_written_once_and_consumed_exactly_once() {
    let tmp = tempfile::tempdir().unwrap();
    let mock = MockServer::start(vec![]).await;
    let _env = shared_data_home();
    let cwd = tmp.path().to_path_buf();
    let id = "rebirth-once";
    save_session_with(
        &cwd,
        id,
        &mock.base_url,
        "original prompt",
        Some("continue once"),
    );

    {
        let mut app = app_for(&cwd, &mock.base_url).0;
        let note = app.resume_rebirth_session(id).unwrap();
        assert_eq!(note.as_deref(), Some("continue once"));
        let saved = hrdr_app::Session::load_path(
            &hrdr_app::session_file_path(app.current_cwd().as_str(), id),
            true,
        )
        .unwrap();
        assert_eq!(
            saved.state.continuation, None,
            "consuming the marker persists its removal before the continuation runs"
        );
    }

    let mut app2 = app_for(&cwd, &mock.base_url).0;
    let again = app2.resume_rebirth_session(id).unwrap();
    assert_eq!(
        again, None,
        "the marker is one-shot: a second explicit resume cannot replay it"
    );
}

#[tokio::test]
async fn explicit_resume_picks_the_named_id_and_refuses_missing_or_busy_targets() {
    let tmp = tempfile::tempdir().unwrap();
    let mock = MockServer::start(vec![]).await;
    let _env = shared_data_home();
    let cwd = tmp.path().to_path_buf();
    let cwd_str = cwd.to_string_lossy().into_owned();
    let target = "named-target";
    save_session_with(
        &cwd,
        target,
        &mock.base_url,
        "target message",
        Some("continue target"),
    );

    // Make another session newer so auto-resume would choose it, proving the
    // explicit path picks the named id rather than the latest session.
    let mut latest_state = hrdr_app::SessionState {
        id: Some("newer-latest".to_string()),
        name: "newer-latest".to_string(),
        cwd: cwd_str.clone(),
        model: "local://test-model".parse().unwrap(),
        base_url: mock.base_url.clone(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("latest message"),
        ],
        transcript: vec![Entry::user("latest message")],
        ..Default::default()
    };
    latest_state.continuation = None;
    let mut latest = hrdr_app::Session::new(latest_state);
    latest.updated = 9_999_999_999;
    latest.save("newer-latest", true).unwrap();
    let (latest_id, _, latest_lock) = hrdr_app::open_latest_session_for_cwd(&cwd_str, true)
        .unwrap()
        .expect("latest session resolves");
    assert_eq!(latest_id, "newer-latest", "the fixture has a newer latest");
    drop(latest_lock);

    let mut app = app_for(&cwd, &mock.base_url).0;
    let note = app.resume_rebirth_session(target).unwrap();
    assert_eq!(app.state().id.as_deref(), Some(target));
    assert_eq!(note.as_deref(), Some("continue target"));
    assert!(
        app.state()
            .messages
            .iter()
            .any(|message| message.content.as_deref() == Some("target message")),
        "the named session's history is adopted, not the newer session's"
    );
    assert!(
        !app.state()
            .messages
            .iter()
            .any(|message| message.content.as_deref() == Some("latest message")),
        "the latest session was not adopted"
    );

    let exe = std::env::current_exe().unwrap().display().to_string();
    let notice = app
        .transcript()
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Notice(text) if text.contains("rebirth") => Some(text.clone()),
            _ => None,
        })
        .expect("a visible rebirth notice is in the transcript");
    assert!(notice.contains(&exe), "notice names the binary: {notice}");
    assert!(
        notice.contains(env!("CARGO_PKG_VERSION")),
        "notice names the crate version: {notice}"
    );
    assert!(
        notice.contains(target),
        "notice names the resumed session: {notice}"
    );

    // Missing target refuses loudly and never falls back to a fresh session.
    let mut fresh = app_for(&cwd, &mock.base_url).0;
    let missing = fresh.resume_rebirth_session("no-such-session").unwrap_err();
    assert!(missing.contains("not found"), "{missing}");
    assert_eq!(fresh.state().id, None);
    assert!(fresh.state().messages.is_empty());

    // A blank target is refused, not treated as absent.
    let blank = fresh.resume_rebirth_session("   ").unwrap_err();
    assert!(blank.contains("empty"), "{blank}");
    assert_eq!(fresh.state().id, None);

    // An unreadable session file fails loudly through the meta error branch.
    let corrupt_path = hrdr_app::session_file_path(&cwd_str, "corrupt-target");
    std::fs::create_dir_all(corrupt_path.parent().unwrap()).unwrap();
    std::fs::write(&corrupt_path, "{not json").unwrap();
    let unreadable = fresh.resume_rebirth_session("corrupt-target").unwrap_err();
    assert!(unreadable.contains("could not be read"), "{unreadable}");
    assert_eq!(fresh.state().id, None);

    // A target held open elsewhere refuses loudly and never steals or falls back.
    save_session_with(&cwd, "busy-target", &mock.base_url, "busy message", None);
    let busy_path = hrdr_app::session_file_path(&cwd_str, "busy-target");
    let (_held, held_lock) = hrdr_app::Session::open_path(&busy_path, true).unwrap();
    let busy = fresh.resume_rebirth_session("busy-target").unwrap_err();
    assert!(busy.contains("another hrdr window"), "{busy}");
    assert_eq!(fresh.state().id, None);
    drop(held_lock);
}

#[tokio::test]
async fn the_continuation_note_runs_as_the_turn_and_the_original_startup_command_is_ignored() {
    let mut h = Harness::new(vec![MockReply::Text("continued".into())]).await;
    let cwd = h.app.current_cwd();
    let id = "rebirth-continuation";
    save_session_with(
        std::path::Path::new(&cwd),
        id,
        &h.app.state().base_url,
        "earlier prompt",
        Some("continue the restart"),
    );

    let note = h
        .app
        .startup_command(Some("original startup command".to_string()), Some(id))
        .unwrap();
    assert_eq!(note.as_deref(), Some("continue the restart"));

    crate::tui::dispatch_launch_command(&mut h.app, note);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            while let Ok(msg) = h.rx.try_recv() {
                h.app.on_turn_msg(msg);
            }
            if !h.app.running()
                && user_entries(&h)
                    .iter()
                    .any(|entry| entry == "continue the restart")
            {
                return;
            }
            tokio::select! {
                msg = h.rx.recv() => {
                    if let Some(msg) = msg {
                        h.app.on_turn_msg(msg);
                    }
                }
                () = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
    })
    .await
    .expect("the continuation turn ran");

    let users = user_entries(&h);
    assert!(
        users.iter().any(|entry| entry == "continue the restart"),
        "the continuation note was submitted as a turn: {users:?}"
    );
    assert!(
        !users
            .iter()
            .any(|entry| entry == "original startup command"),
        "the original startup command was ignored: {users:?}"
    );
    assert!(
        h.app.transcript().iter().any(
            |entry| matches!(&entry.kind, EntryKind::Assistant(text) if text.contains("continued"))
        ),
        "the model answered the continuation turn"
    );
}

/// The in-flight `rebirth` tool call a restart cancels leaves no dangling entry:
/// the transcript block is settled by `end_open_tools` through
/// `settle_interrupted_turn`, the saved history's dangling tool call is repaired
/// by the turn-start backfill with `[interrupted]`, and the continuation turn
/// sends a valid request.
#[cfg(unix)]
#[tokio::test]
async fn an_in_flight_rebirth_tool_call_is_settled_and_the_next_turn_repairs_history() {
    let fixture = fixture(vec![
        MockReply::ToolCall {
            name: "rebirth".to_string(),
            args: "{}".to_string(),
        },
        MockReply::Text("continued".to_string()),
    ])
    .await;
    let Fixture {
        mut app,
        mut rx,
        mock,
        _tmp: tmp,
        _env: _env_guard,
    } = fixture;
    let cwd = tmp.path().to_path_buf();
    let action = app.submit_input("go".to_string());
    assert!(matches!(action, Action::None));

    let request = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let msg = rx.recv().await.expect("turn channel open");
            match msg {
                TurnMsg::Rebirth(request) => return *request,
                msg => app.on_turn_msg(msg),
            }
        }
    })
    .await
    .expect("the rebirth tool asked the frontend");
    assert!(
        app.transcript().iter().any(|entry| matches!(
            &entry.kind,
            EntryKind::Tool { name, done: false, .. } if name == "rebirth"
        )),
        "the rebirth tool call is open in the transcript while in flight"
    );

    let plan = app
        .handle_rebirth_request(request)
        .await
        .expect("the accepted rebirth returns a plan");
    let id = plan.session_id.clone();
    let settled = app
        .transcript()
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Tool {
                name,
                done,
                result,
                ok,
                ..
            } if name == "rebirth" => Some((*done, *ok, result.clone())),
            _ => None,
        })
        .expect("the rebirth tool entry survives settlement");
    assert!(
        settled.0 && !settled.1 && settled.2.contains("interrupted"),
        "end_open_tools settled the cancelled call: {settled:?}"
    );

    let path = hrdr_app::session_file_path(&cwd.to_string_lossy(), &id);
    let saved = hrdr_app::Session::load_path(&path, true).expect("saved session loads");
    assert!(
        saved.state.messages.iter().any(|message| {
            message
                .tool_calls
                .as_ref()
                .is_some_and(|calls| calls.iter().any(|call| call.function.name == "rebirth"))
        }),
        "the saved history still carries the in-flight assistant tool call for the turn-start repair"
    );
    let saved_tool = saved
        .state
        .transcript
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Tool { name, done, .. } if name == "rebirth" => Some(*done),
            _ => None,
        })
        .expect("the persisted transcript carries the tool entry");
    assert!(
        saved_tool,
        "the persisted transcript block is settled, not left spinning"
    );

    drop(app);
    let (mut resumed, mut resumed_rx) = app_for(&cwd, &mock.base_url);
    let note = resumed.resume_rebirth_session(&id).unwrap();
    assert_eq!(note.as_deref(), Some(hrdr_tools::DEFAULT_REBIRTH_NOTE));
    submit_and_settle(
        &mut resumed,
        &mut resumed_rx,
        hrdr_tools::DEFAULT_REBIRTH_NOTE.to_string(),
    )
    .await;

    let bodies = mock.bodies();
    let last = bodies.last().expect("the continuation turn sent a request");
    assert!(
        last.contains("[interrupted]"),
        "the turn-start backfill repaired the dangling rebirth tool call: {last}"
    );
    assert!(
        resumed
            .transcript()
            .iter()
            .all(|entry| !matches!(&entry.kind, EntryKind::Tool { done: false, .. })),
        "no tool entry is left spinning after the restart"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn unsent_composer_drafts_attachments_and_stash_refuse_rebirth_without_side_effects() {
    let mut h = Harness::new(vec![MockReply::Text("ready".into())]).await;
    h.submit("hi").await;
    h.save_drain().await;

    h.app.editor.set_content("half-typed thought");
    let (req, reply_rx) = request("carry on");
    assert!(h.app.handle_rebirth_request(req).await.is_none());
    let RebirthReply::Refused { reason } = reply_rx.await.expect("refusal") else {
        panic!("expected refusal");
    };
    assert!(
        reason.contains("composer holds an unsent draft"),
        "{reason}"
    );
    assert_eq!(
        h.app.editor.content(),
        "half-typed thought",
        "the draft is not cleared by the refusal"
    );
    assert_eq!(h.app.state().continuation, None);

    h.app.editor.set_content("");
    install_png_clipboard(&mut h);
    h.ctrl(']');
    assert_eq!(h.app.pending_attachments.len(), 1);
    let (req, reply_rx) = request("carry on");
    assert!(h.app.handle_rebirth_request(req).await.is_none());
    let RebirthReply::Refused { reason } = reply_rx.await.expect("refusal") else {
        panic!("expected refusal");
    };
    assert!(
        reason.contains("1 pending attachment"),
        "the refusal names the attachment: {reason}"
    );
    assert_eq!(h.app.pending_attachments.len(), 1);

    h.app.pending_attachments.clear();
    h.type_str("stash this");
    h.ctrl('s');
    assert_eq!(h.app.stash.len(), 1);
    assert_eq!(h.app.editor.content().trim(), "");
    let (req, reply_rx) = request("carry on");
    assert!(h.app.handle_rebirth_request(req).await.is_none());
    let RebirthReply::Refused { reason } = reply_rx.await.expect("refusal") else {
        panic!("expected refusal");
    };
    assert!(reason.contains("1 stashed draft"), "{reason}");
    assert_eq!(h.app.stash.len(), 1, "the stashed draft is kept");
    assert_eq!(h.app.state().continuation, None);
}

#[cfg(unix)]
#[tokio::test]
async fn a_draft_on_another_pane_refuses_rebirth_and_stays_saved_on_its_pane() {
    let mut h = Harness::new(vec![MockReply::Text("ready".into())]).await;
    h.submit("hi").await;
    h.save_drain().await;

    register_subagent_with_tool(&mut h.app, 7, "call-sub", "done");
    h.app.focus_pane(hrdr_app::PaneId(7));
    h.type_str("draft for the sub pane");
    h.app.focus_pane(hrdr_app::PaneId::MAIN);
    assert_eq!(
        h.app.editor.content(),
        "",
        "the active main composer is empty"
    );
    let sub_draft = &h.app.panes.subs()[0].view.draft;
    assert_eq!(sub_draft, "draft for the sub pane");

    let (req, reply_rx) = request("carry on");
    assert!(h.app.handle_rebirth_request(req).await.is_none());
    let RebirthReply::Refused { reason } = reply_rx.await.expect("refusal") else {
        panic!("expected refusal");
    };
    assert!(
        reason.contains("unsent draft(s) on other panes"),
        "the refusal names the pane draft: {reason}"
    );
    assert_eq!(
        h.app.panes.subs()[0].view.draft,
        "draft for the sub pane",
        "the pane draft was not lost"
    );
    assert_eq!(h.app.state().continuation, None);
}

#[tokio::test]
async fn a_rebirth_turn_msg_queues_the_pending_request_for_the_driver() {
    let mut h = Harness::new(vec![]).await;
    let (req, _reply) = request("queued note");
    h.app.on_turn_msg(TurnMsg::Rebirth(Box::new(req)));
    let queued = h
        .app
        .take_pending_rebirth_request()
        .expect("the driver takes the queued request");
    assert_eq!(queued.note, "queued note");
    assert!(
        h.app.take_pending_rebirth_request().is_none(),
        "taking the pending request consumes it"
    );
}

#[tokio::test]
async fn startup_command_consumes_a_pending_auto_resume_without_a_rebirth_target() {
    let mut h = Harness::new(vec![]).await;
    h.app.pending_auto_resume = true;
    assert_eq!(
        h.app
            .startup_command(Some("ordinary command".to_string()), None)
            .unwrap(),
        Some("ordinary command".to_string())
    );
    assert!(
        !h.app.pending_auto_resume,
        "the ordinary startup consumed the pending auto-resume"
    );
    assert!(
        h.app.auto_resume_in_flight,
        "the ordinary startup launched the background resume lookup"
    );
    assert_eq!(h.app.startup_command(None, None).unwrap(), None);
}

// ---- messaging shutdown, restore and queued-peer refusal ----

async fn start_messaging_for_test(h: &mut Harness, name: &str) -> String {
    h.app.reserve_session_id(name);
    h.app.await_saves().await.expect("saves succeed");
    h.app.sync_messaging();
    h.wait_for("messaging start", |msg| {
        matches!(msg, TurnMsg::MessagingStarted(..))
    })
    .await;
    assert!(
        h.app.messaging.is_active(),
        "messaging started: {:?}",
        h.app.toasts.last_body()
    );
    h.app.state().id.clone().expect("reserved session id")
}

struct TestPeer {
    runtime: Messaging,
    _mailbox: std::sync::Arc<hrdr_agent::Mailbox>,
}

async fn test_peer(name: &str) -> TestPeer {
    let mailbox = hrdr_agent::Mailbox::new();
    let runtime = Messaging::start(
        UserDirectory::open().unwrap(),
        format!("rebirth-peer-{name}-{}", std::process::id()),
        name.to_string(),
        "/peer/cwd".to_string(),
        mailbox.clone(),
    )
    .await
    .unwrap();
    TestPeer {
        runtime,
        _mailbox: mailbox,
    }
}

async fn find_peer(peer: &Messaging, session_id: &str) -> Option<SessionDescriptor> {
    peer.discover()
        .await
        .unwrap()
        .into_iter()
        .find(|descriptor| descriptor.session_id == session_id)
}

#[cfg(unix)]
#[tokio::test]
async fn a_successful_rebirth_closes_peer_messaging_like_exit() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("ready".into())]).await;
    let id = start_messaging_for_test(&mut h, "rebirth messaging exit").await;
    let sender = test_peer("rebirth-close").await;
    assert!(find_peer(&sender.runtime, &id).await.is_some());

    let (req, reply_rx) = request("carry on");
    let plan = h
        .app
        .handle_rebirth_request(req)
        .await
        .expect("accepted rebirth");
    assert_eq!(plan.session_id, id);
    assert!(matches!(
        reply_rx.await.expect("reply"),
        RebirthReply::Accepted
    ));
    assert!(
        !h.app.messaging.is_active(),
        "the successful exit closed the messaging runtime"
    );
    assert!(
        find_peer(&sender.runtime, &id).await.is_none(),
        "the session left discovery like a quit"
    );
    assert_eq!(h.app.messaging.undelivered_on_exit, 0);
    sender.runtime.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_save_failure_restarts_messaging_for_the_live_session() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("ready".into())]).await;
    h.submit("hi").await;
    h.save_drain().await;
    let id = h.app.state().id.clone().expect("session id");
    h.app.sync_messaging();
    h.wait_for("messaging start", |msg| {
        matches!(msg, TurnMsg::MessagingStarted(..))
    })
    .await;
    assert!(h.app.messaging.is_active());
    let sender = test_peer("rebirth-restore").await;
    assert!(find_peer(&sender.runtime, &id).await.is_some());

    let cwd = h.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &id);
    std::fs::remove_file(&path).expect("remove session file");
    std::fs::create_dir(&path).expect("block the save");

    let (req, _reply_rx) = request("carry on");
    assert!(
        h.app.handle_rebirth_request(req).await.is_none(),
        "a save failure returns no plan"
    );
    assert!(!h.app.should_quit);
    h.wait_for("messaging restore", |msg| {
        matches!(msg, TurnMsg::MessagingStarted(..))
    })
    .await;
    assert!(
        h.app.messaging.is_active(),
        "messaging is restored after the aborted rebirth"
    );
    assert!(
        find_peer(&sender.runtime, &id).await.is_some(),
        "the live session is published again"
    );
    assert_eq!(
        h.app.messaging.undelivered_on_exit, 0,
        "the aborted shutdown's undelivered count is rolled back"
    );
    std::fs::remove_dir(&path).expect("restore session path");
    sender.runtime.close().await;
}

#[tokio::test]
async fn peer_input_queued_before_admission_closes_is_refused_by_the_recheck_and_messaging_restores()
 {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("ready".into())]).await;
    let id = start_messaging_for_test(&mut h, "rebirth late peer").await;
    let sender = test_peer("rebirth-late").await;
    let target = find_peer(&sender.runtime, &id).await.unwrap();
    // Admission is still open when the peer message is accepted; closing it
    // leaves the message queued, and the post-close recheck must catch it.
    assert_eq!(
        sender
            .runtime
            .send(&target, "late message".into())
            .await
            .unwrap(),
        SendStatus::Accepted
    );
    assert_eq!(h.app.registry.pending_peers(hrdr_agent::MAIN_KEY), 1);

    let err = h
        .app
        .stop_messaging_and_recheck_rebirth()
        .await
        .expect_err("the queued peer input refuses the exit");
    assert!(
        err.contains("queued peer message"),
        "the refusal names the peer input: {err}"
    );
    assert_eq!(
        h.app.registry.pending_peers(hrdr_agent::MAIN_KEY),
        1,
        "the accepted peer message stays queued on the live session"
    );
    assert_eq!(
        h.app.messaging.undelivered_on_exit, 0,
        "a refusal restores the pre-exit undelivered count"
    );
    h.wait_for("messaging restore", |msg| {
        matches!(msg, TurnMsg::MessagingStarted(..))
    })
    .await;
    assert!(
        h.app.messaging.is_active(),
        "messaging is restored after the queued-peer refusal"
    );
    assert!(find_peer(&sender.runtime, &id).await.is_some());
    sender.runtime.close().await;
}
