//! Startup: the context-window probe, the startup checks and the window a resume
//! switch derives.

use super::*;

/// On startup the endpoint is asked for the model's context window, so the
/// status bar's gauge has an "of Y" side without one being configured.
///
/// Regression: the only context probe ran on a `/model` switch, so a session
/// against an endpoint that advertises its window (vLLM's `max_model_len` here)
/// still opened with a bare token count and no compaction threshold.
#[tokio::test]
async fn the_context_window_is_probed_from_the_endpoint_on_startup() {
    let mut h = Harness::new(vec![]).await;

    // Nothing configured: the probe asks the endpoint and posts what it says.
    h.app.state_mut().usage.context_window = None;
    h.app.spawn_context_probe();
    let msg = tokio::time::timeout(std::time::Duration::from_secs(5), h.rx.recv())
        .await
        .expect("the probe posts a context window")
        .expect("the channel is open");
    assert!(
        matches!(msg, TurnMsg::ContextWindow(_, hrdr_app::PaneId::MAIN, _, w) if w == MOCK_CONTEXT_WINDOW),
        "the probe posts the endpoint's advertised window"
    );
    h.app.on_turn_msg(msg);
    assert_eq!(
        h.app.state().usage.context_window,
        Some(MOCK_CONTEXT_WINDOW),
        "the probed window reaches the status bar"
    );

    // Already known (config, provider entry, or restored session): left alone,
    // and no request is made.
    h.app.state_mut().usage.context_window = Some(1000);
    h.app.spawn_context_probe();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(300), h.rx.recv())
            .await
            .is_err(),
        "a configured window is not re-probed"
    );
    assert_eq!(h.app.state().usage.context_window, Some(1000));
}

/// Take the startup context probe's answer off the channel without applying it,
/// so a test can deliver it late.
async fn take_context_probe_answer(h: &mut Harness) -> TurnMsg {
    h.app.state_mut().usage.context_window = None;
    h.app.spawn_context_probe();
    let msg = tokio::time::timeout(std::time::Duration::from_secs(5), h.rx.recv())
        .await
        .expect("the probe posts a context window")
        .expect("the channel is open");
    assert!(
        matches!(&msg, TurnMsg::ContextWindow(_, hrdr_app::PaneId::MAIN, _, w) if *w == MOCK_CONTEXT_WINDOW),
        "the probe posts the endpoint's advertised window"
    );
    msg
}

/// Let the task that hands a probed window to the agent run to completion.
async fn let_the_window_reach_the_agent() {
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
}

/// The answer a probe gives is about the model it asked about: one that lands after
/// a startup auto-resume swapped a saved session in leaves the resumed window alone,
/// on the status bar and on the agent.
///
/// Regression: a session resumed onto a 1M-window model kept auto-compacting at
/// the threshold of the launch model's 200k window, because the launch model's
/// late probe answer overwrote the restored window (and latched the agent as
/// probed, so nothing corrected it afterwards).
#[tokio::test]
async fn a_probe_answer_for_a_model_the_agent_has_left_is_dropped() {
    let mut h = Harness::with_offline_zen(vec![]).await;
    let late = take_context_probe_answer(&mut h).await;

    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: "zen://pro".parse().unwrap(),
        messages: vec![hrdr_agent::Message::system("saved system")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(1_000_000),
            ..Default::default()
        },
        ..Default::default()
    };
    h.app.auto_resume_state(saved, "resumed-1m".to_string());
    h.settle_switch().await;
    h.app.sync_panes();
    assert_eq!(h.app.state().usage.context_window, Some(1_000_000));
    assert_eq!(h.app.agent.lock().await.context_window(), Some(1_000_000));

    h.app.on_turn_msg(late);
    let_the_window_reach_the_agent().await;
    h.app.sync_panes();

    assert_eq!(
        h.app.agent.lock().await.context_window(),
        Some(1_000_000),
        "the agent keeps the resumed model's window"
    );
    assert_eq!(
        h.app.state().usage.context_window,
        Some(1_000_000),
        "the status bar keeps the resumed model's window"
    );
}

/// A probe answer for the model the agent is still on reaches both the status bar
/// and the agent, which compacts against it.
#[tokio::test]
async fn a_probe_answer_for_the_current_model_reaches_the_pane_and_the_agent() {
    let mut h = Harness::new(vec![]).await;
    h.app.agent.lock().await.set_context_window(None);
    let answer = take_context_probe_answer(&mut h).await;

    // The status bar takes it on the spot, not by way of the agent's registry
    // entry once the hand-off below has run.
    h.app.on_turn_msg(answer);
    assert_eq!(
        h.app.state().usage.context_window,
        Some(MOCK_CONTEXT_WINDOW),
        "the probed window reaches the status bar"
    );

    let_the_window_reach_the_agent().await;
    assert_eq!(
        h.app.agent.lock().await.context_window(),
        Some(MOCK_CONTEXT_WINDOW),
        "the probed window reaches the agent"
    );
}

/// Where the `session_start` hook of [`startup_checks_app`] saves its payload,
/// relative to the session's cwd.
const SESSION_START_PAYLOAD: &str = "session-start.json";

/// An app launched on `launch` with startup `auto_resume` deferred the way
/// `hrdr_tui::run` defers it, and one `session_start` hook that saves the payload
/// it is given to [`SESSION_START_PAYLOAD`].
///
/// `local` is defined as a provider table pointing at `base_url`: a resume onto
/// another `local://` model switches the agent, and a switch re-resolves the
/// endpoint from the provider, never from `AgentConfig::base_url`.
fn startup_checks_app(base_url: String, cwd: std::path::PathBuf, launch: &str) -> App {
    startup_checks_app_with(base_url, cwd, launch, |_| {})
}

/// [`startup_checks_app`] with the config open to the caller.
fn startup_checks_app_with(
    base_url: String,
    cwd: std::path::PathBuf,
    launch: &str,
    configure: impl FnOnce(&mut AgentConfig),
) -> App {
    let mut config = AgentConfig {
        base_url: base_url.clone(),
        model: launch.parse().unwrap(),
        cwd,
        sandbox: hrdr_tools::SandboxMode::None,
        hooks: vec![hrdr_agent::HookConfig {
            event: Some("session_start".to_string()),
            on: "*".to_string(),
            glob: None,
            run: format!("cat > {SESSION_START_PAYLOAD}"),
            timeout_secs: None,
            timeout_ms: None,
        }],
        ..Default::default()
    };
    config.providers.insert(
        "local".to_string(),
        hrdr_agent::ProviderConfig {
            base_url,
            ..Default::default()
        },
    );
    configure(&mut config);
    let ui = hrdr_app::UiConfig {
        auto_resume: true,
        ..Default::default()
    };
    App::new_with_options(config, ui, TEST_LOGO, false, true, test_clipboard).unwrap()
}

/// The model the `session_start` hook was told about, once it has run.
fn session_start_model(cwd: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(cwd.join(SESSION_START_PAYLOAD)).ok()?;
    let payload: serde_json::Value = serde_json::from_str(&text).ok()?;
    payload["model"].as_str().map(str::to_string)
}

/// Apply every message `app` is sent, noting the model each context-probe answer
/// names in `probed`, until `done` holds — or, with `done` never holding, until a
/// [`TurnMsg::AutoResumeLoaded`] arrives, which is returned unapplied.
async fn drive_startup(
    app: &mut App,
    rx: &mut mpsc::Receiver<TurnMsg>,
    probed: &mut Vec<hrdr_agent::ModelRef>,
    what: &str,
    done: impl Fn(&App, &[hrdr_agent::ModelRef]) -> bool,
) -> Option<TurnMsg> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !done(app, probed) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        // A short wait, so a hook's file is looked for between messages.
        let Ok(msg) = tokio::time::timeout(std::time::Duration::from_millis(20), rx.recv()).await
        else {
            continue;
        };
        let msg = msg.expect("the channel is open");
        match msg {
            msg @ TurnMsg::AutoResumeLoaded { .. } => return Some(msg),
            TurnMsg::ContextWindow(generation, pane, model, window) => {
                probed.push(model.clone());
                app.on_turn_msg(TurnMsg::ContextWindow(generation, pane, model, window));
            }
            other => app.on_turn_msg(other),
        }
    }
    None
}

/// The startup checks (health check, context probe, `session_start` hooks) wait
/// for startup auto-resume and for the identity switch of the session it adopted;
/// then the `session_start` hook is told the resumed model, no context-probe
/// answer names the launch model the resume replaced, and the window the agent
/// and the status bar end with is the one probed for the resumed model.
///
/// Regression: they started with the launch config's fresh session while the
/// auto-resume lookup was in flight, so a session resumed onto another model
/// was probed, hooked and health-checked as the launch model.
#[tokio::test]
async fn startup_checks_wait_for_auto_resume_and_the_hook_sees_the_resumed_model() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let saved_id = save_hub_test_session(&mock.base_url, &cwd.display().to_string(), "Resumed");
    let mut app = startup_checks_app(mock.base_url.clone(), cwd.clone(), "local://launch-model");
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    let mut probed = Vec::new();

    app.spawn_auto_resume();
    app.spawn_startup_checks();
    assert!(
        app.deferred_startup_checks,
        "the startup checks wait while auto-resume is in flight"
    );

    let loaded = drive_startup(&mut app, &mut rx, &mut probed, "auto-resume", |_, _| false)
        .await
        .expect("auto-resume reports what it found");
    app.on_turn_msg(loaded);
    assert_eq!(app.state().id.as_deref(), Some(saved_id.as_str()));
    assert!(
        app.deferred_startup_checks,
        "the startup checks wait for the resumed session's identity switch too"
    );

    drive_startup(
        &mut app,
        &mut rx,
        &mut probed,
        "the session_start hook",
        |_, _| session_start_model(&cwd).is_some(),
    )
    .await;
    assert!(!app.deferred_startup_checks);
    assert_eq!(
        session_start_model(&cwd).as_deref(),
        Some("test-model"),
        "the session_start hook runs for the resumed model"
    );
    assert!(
        probed.iter().all(|m| m.model() == "test-model"),
        "no context probe asks about the launch model, got {probed:?}"
    );
    assert_eq!(
        app.agent.lock().await.context_window(),
        Some(MOCK_CONTEXT_WINDOW),
        "the agent holds the window probed for the resumed model"
    );
    assert_eq!(
        app.state().usage.context_window,
        Some(MOCK_CONTEXT_WINDOW),
        "the status bar shows the window probed for the resumed model"
    );
}

/// Save a `local://test-model` session for `cwd` that carries a saved context
/// window of `saved_window`, and return its id.
fn save_session_with_window(base_url: &str, cwd: &str, saved_window: u32) -> String {
    let mut saved = hrdr_app::SessionState {
        name: "Stale window".to_string(),
        cwd: cwd.to_string(),
        model: "local://test-model".parse().unwrap(),
        base_url: base_url.to_string(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("earlier prompt"),
            hrdr_agent::Message::assistant("earlier reply"),
        ],
        transcript: vec![Entry::user("earlier prompt")],
        ..Default::default()
    };
    saved.usage.context_window = Some(saved_window);
    hrdr_app::save_session(&saved, true)
        .unwrap()
        .unwrap()
        .id
        .clone()
}

/// A stale window saved with a session the resume switches onto, far larger than
/// the one its model's endpoint reports.
const STALE_SAVED_WINDOW: u32 = 200_000;

/// A session resumed onto another model ends with the window derived for that
/// model, not the stale one its file saved, on the agent (whose auto-compaction
/// threshold it sets) and on the status bar alike.
///
/// Regression: the saved window outranked a freshly derived one, so the resume
/// switch adopted it as the agent's window and never probed the endpoint.
#[tokio::test]
async fn a_resume_switch_derives_the_resumed_models_window_over_the_saved_one() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let saved_id = save_session_with_window(
        &mock.base_url,
        &cwd.display().to_string(),
        STALE_SAVED_WINDOW,
    );
    let mut app = startup_checks_app(mock.base_url.clone(), cwd.clone(), "local://launch-model");
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    let mut probed = Vec::new();

    app.spawn_auto_resume();
    app.spawn_startup_checks();
    let loaded = drive_startup(&mut app, &mut rx, &mut probed, "auto-resume", |_, _| false)
        .await
        .expect("auto-resume reports what it found");
    app.on_turn_msg(loaded);
    assert_eq!(app.state().id.as_deref(), Some(saved_id.as_str()));
    assert!(app.adoption_switch.is_some(), "the resume switches models");

    drive_startup(
        &mut app,
        &mut rx,
        &mut probed,
        "the resume switch to settle",
        |app, _| app.adoption_switch.is_none(),
    )
    .await;
    assert_eq!(
        app.agent.lock().await.context_window(),
        Some(MOCK_CONTEXT_WINDOW),
        "the agent compacts at the resumed model's own window"
    );
    assert_eq!(app.state().usage.context_window, Some(MOCK_CONTEXT_WINDOW));
}

/// A session resumed onto the model the agent is already on (no switch) also
/// ends with the window derived for it rather than the stale saved one.
///
/// Regression: the saved window became the pane's, which kept the startup probe
/// from asking, and the agent was never told a window at all.
#[tokio::test]
async fn a_resume_without_a_switch_derives_the_window_over_the_saved_one() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let saved_id = save_session_with_window(
        &mock.base_url,
        &cwd.display().to_string(),
        STALE_SAVED_WINDOW,
    );
    let mut app = startup_checks_app(mock.base_url.clone(), cwd.clone(), "local://test-model");
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    let mut probed = Vec::new();

    app.spawn_auto_resume();
    app.spawn_startup_checks();
    let loaded = drive_startup(&mut app, &mut rx, &mut probed, "auto-resume", |_, _| false)
        .await
        .expect("auto-resume reports what it found");
    app.on_turn_msg(loaded);
    assert_eq!(app.state().id.as_deref(), Some(saved_id.as_str()));
    assert!(app.adoption_switch.is_none(), "the agent is already on it");

    drive_startup(
        &mut app,
        &mut rx,
        &mut probed,
        "the re-derived window",
        |app, _| app.state().usage.context_window == Some(MOCK_CONTEXT_WINDOW),
    )
    .await;
    // The agent is handed the same answer on a task of its own.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while app.agent.lock().await.context_window() != Some(MOCK_CONTEXT_WINDOW) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the agent never got the re-derived window"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// A session resumed onto another provider leaves the pane's (and so the saved
/// session's) endpoint on the resumed provider's, which is also the agent's.
#[tokio::test]
async fn a_resume_switch_moves_the_session_endpoint_to_the_resumed_provider() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let launch = MockServer::start(vec![]).await;
    let resumed = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let mut saved = hrdr_app::SessionState {
        name: "Other provider".to_string(),
        cwd: cwd.display().to_string(),
        model: "other://test-model".parse().unwrap(),
        base_url: resumed.base_url.clone(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("earlier prompt"),
            hrdr_agent::Message::assistant("earlier reply"),
        ],
        transcript: vec![Entry::user("earlier prompt")],
        ..Default::default()
    };
    saved.usage.context_window = Some(STALE_SAVED_WINDOW);
    hrdr_app::save_session(&saved, true).unwrap().unwrap();
    let mut app = startup_checks_app_with(
        launch.base_url.clone(),
        cwd.clone(),
        "local://test-model",
        |config| {
            config.providers.insert(
                "other".to_string(),
                hrdr_agent::ProviderConfig {
                    base_url: resumed.base_url.clone(),
                    ..Default::default()
                },
            );
        },
    );
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    let mut probed = Vec::new();

    app.spawn_auto_resume();
    app.spawn_startup_checks();
    let loaded = drive_startup(&mut app, &mut rx, &mut probed, "auto-resume", |_, _| false)
        .await
        .expect("auto-resume reports what it found");
    app.on_turn_msg(loaded);
    drive_startup(
        &mut app,
        &mut rx,
        &mut probed,
        "the resume switch to settle",
        |app, _| app.adoption_switch.is_none(),
    )
    .await;
    assert_eq!(
        app.agent.lock().await.endpoint_base_url(),
        resumed.base_url,
        "the agent talks to the resumed provider"
    );
    assert_eq!(
        app.state().base_url,
        resumed.base_url,
        "the session records the endpoint the agent talks to"
    );
}

/// A resume onto the built-in `openai` with an OpenAI OAuth login (and no key)
/// leaves the pane on the Codex endpoint the agent is switched to, not on the
/// provider's API-key endpoint from the config.
///
/// Regression: the switch judged "is the provider moving?" against the chrome,
/// which a resume has already put on the saved identity, so it reported no
/// endpoint, and the pane kept the config's `api.openai.com` — the endpoint
/// without the OAuth derivation — while the agent talked to the Codex backend.
#[tokio::test]
async fn a_resume_onto_openai_oauth_shows_the_endpoint_the_agent_uses() {
    let _data_home = isolated_data_home();
    let creds = hrdr_agent::OAuthCreds {
        access: "acc".into(),
        refresh: "ref".into(),
        expires_ms: u64::MAX / 2,
        account_id: None,
    };
    hrdr_agent::save_oauth("openai", &creds, false).expect("seed openai oauth");
    let mut h = Harness::new(vec![]).await;
    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: "openai://gpt-5.5".parse().unwrap(),
        messages: vec![hrdr_agent::Message::system("sys")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(STALE_SAVED_WINDOW),
            ..Default::default()
        },
        ..Default::default()
    };
    h.app.auto_resume_state(saved, "old".to_string());
    h.settle_switch().await;
    h.app.sync_panes();

    let endpoint = h.app.agent.lock().await.endpoint_base_url();
    assert_eq!(endpoint, hrdr_agent::CHATGPT_CODEX_BASE_URL);
    assert_eq!(
        h.app.state().base_url,
        endpoint,
        "the pane names the endpoint the agent talks to"
    );
}

/// A `/model` switch that stays on one provider still moves the pane to the
/// endpoint the agent adopts: here an OpenAI OAuth login appears between the
/// launch and the switch, so `openai` moves from the endpoint it launched on to the
/// Codex backend without its name changing.
///
/// Regression: the switch posted an endpoint only when the provider name changed,
/// so the pane went on naming the old endpoint.
#[tokio::test]
async fn a_same_provider_switch_shows_the_endpoint_the_agent_moves_to() {
    let _data_home = isolated_data_home();
    let mut h = Harness::build_with(vec![], 50, hrdr_tools::SandboxMode::None, false, |config| {
        config.model = "openai://gpt-5".parse().unwrap()
    })
    .await;
    let launched = h.app.state().base_url.clone();
    assert_ne!(launched, hrdr_agent::CHATGPT_CODEX_BASE_URL);
    let creds = hrdr_agent::OAuthCreds {
        access: "acc".into(),
        refresh: "ref".into(),
        expires_ms: u64::MAX / 2,
        account_id: None,
    };
    hrdr_agent::save_oauth("openai", &creds, false).expect("seed openai oauth");

    h.app
        .apply_model_choice_for_test("openai", "gpt-5.5", Some(400_000));
    h.settle_switch().await;
    h.app.sync_panes();

    let endpoint = h.app.agent.lock().await.endpoint_base_url();
    assert_eq!(endpoint, hrdr_agent::CHATGPT_CODEX_BASE_URL);
    assert_eq!(
        h.app.state().base_url,
        endpoint,
        "the pane names the endpoint the agent moved to"
    );
}

/// With no saved session to resume, the startup checks run for the launch model
/// once auto-resume has found nothing.
#[tokio::test]
async fn startup_checks_run_for_the_launch_model_when_there_is_nothing_to_resume() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let mut app = startup_checks_app(mock.base_url.clone(), cwd.clone(), "local://test-model");
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    let mut probed = Vec::new();

    app.spawn_auto_resume();
    app.spawn_startup_checks();
    assert!(app.deferred_startup_checks);
    let loaded = drive_startup(&mut app, &mut rx, &mut probed, "auto-resume", |_, _| false)
        .await
        .expect("auto-resume reports what it found");
    app.on_turn_msg(loaded);
    assert!(app.state().id.is_none(), "there was nothing to resume");
    assert!(
        !app.deferred_startup_checks,
        "the startup checks start once auto-resume found nothing"
    );

    drive_startup(
        &mut app,
        &mut rx,
        &mut probed,
        "the context probe and the session_start hook",
        |_, probed| !probed.is_empty() && session_start_model(&cwd).is_some(),
    )
    .await;
    assert_eq!(
        probed,
        vec![
            "local://test-model"
                .parse::<hrdr_agent::ModelRef>()
                .unwrap()
        ],
        "the context probe asks about the launch model"
    );
    assert_eq!(app.state().usage.context_window, Some(MOCK_CONTEXT_WINDOW));
    assert_eq!(session_start_model(&cwd).as_deref(), Some("test-model"));
}

/// `/new` cancelling a startup auto-resume that has not started yet still runs
/// the startup checks it held back, for the fresh session.
#[tokio::test]
async fn startup_checks_run_once_new_cancels_a_pending_auto_resume() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let mut app = startup_checks_app(mock.base_url.clone(), cwd.clone(), "local://test-model");
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    let mut probed = Vec::new();

    assert!(app.pending_auto_resume);
    app.spawn_startup_checks();
    assert!(app.deferred_startup_checks);

    app.submit_input("/new".to_string());
    assert!(!app.pending_auto_resume);
    assert!(
        !app.deferred_startup_checks,
        "/new cancelling auto-resume starts the startup checks"
    );
    drive_startup(
        &mut app,
        &mut rx,
        &mut probed,
        "the context probe and the session_start hook",
        |_, probed| !probed.is_empty() && session_start_model(&cwd).is_some(),
    )
    .await;
    assert_eq!(session_start_model(&cwd).as_deref(), Some("test-model"));
}

/// The window [`save_refused_resume_session`] saves: one the probe never
/// answers, so a pane still showing it is still on the saved session's chrome.
const REFUSED_RESUME_SAVED_WINDOW: u32 = 1_000;

/// Save a session on `anthropic://default`, which the agent refuses to adopt (no
/// unnamed model on the native Anthropic backend) without any network: it is not
/// a ChatGPT identity, so nothing is fetched to confirm it. Returns its id.
fn save_refused_resume_session(cwd: &std::path::Path, base_url: &str) -> String {
    let saved = hrdr_app::SessionState {
        name: "Unnamed Anthropic".to_string(),
        cwd: cwd.display().to_string(),
        model: "anthropic://default".parse().unwrap(),
        base_url: base_url.to_string(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("earlier prompt"),
            hrdr_agent::Message::assistant("earlier reply"),
        ],
        transcript: vec![Entry::user("earlier prompt")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(REFUSED_RESUME_SAVED_WINDOW),
            ..Default::default()
        },
        ..Default::default()
    };
    hrdr_app::save_session(&saved, true)
        .unwrap()
        .unwrap()
        .id
        .clone()
}

/// A resume whose identity switch is refused still releases the startup checks
/// it held. The saved session is one the agent refuses
/// ([`save_refused_resume_session`]); the agent stays on the launch model, the
/// chrome goes back to it, and the checks run for that.
#[tokio::test]
async fn a_refused_resume_switch_still_releases_the_startup_checks() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let saved_id = save_refused_resume_session(&cwd, &mock.base_url);
    let mut app = startup_checks_app(mock.base_url.clone(), cwd.clone(), "local://test-model");
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    let mut probed = Vec::new();

    app.spawn_auto_resume();
    app.spawn_startup_checks();
    let loaded = drive_startup(&mut app, &mut rx, &mut probed, "auto-resume", |_, _| false)
        .await
        .expect("auto-resume reports what it found");
    app.on_turn_msg(loaded);
    assert_eq!(app.state().id.as_deref(), Some(saved_id.as_str()));
    assert!(
        app.adoption_switch.is_some(),
        "the resume started a switch onto the saved identity"
    );
    assert!(app.deferred_startup_checks);

    drive_startup(
        &mut app,
        &mut rx,
        &mut probed,
        "a context window and the session_start hook",
        |app, _| app.state().usage.context_window.is_some() && session_start_model(&cwd).is_some(),
    )
    .await;
    assert!(app.adoption_switch.is_none());
    assert!(
        !app.deferred_startup_checks,
        "the refused switch's completion releases the startup checks"
    );
    assert_eq!(
        app.agent.lock().await.model_ref().to_string(),
        "local://test-model",
        "the switch was refused, so the agent stayed on the launch model"
    );
    assert_eq!(session_start_model(&cwd).as_deref(), Some("test-model"));
    // The chrome is back on the identity the agent stayed on, so the startup
    // probe's answer for it is taken rather than dropped as another model's.
    assert_eq!(app.state().model.to_string(), "local://test-model");
    assert_eq!(app.state().base_url, mock.base_url);
    assert_eq!(app.state().usage.context_window, Some(MOCK_CONTEXT_WINDOW));
    // And the session's file records the identity that actually ran.
    app.autosave();
    app.await_saves().await.expect("the save lands");
    let file = hrdr_app::Session::load(&cwd.display().to_string(), &saved_id, true).unwrap();
    assert_eq!(file.state.model.to_string(), "local://test-model");
    // The health check is spawned first of the checks, and with no credential to
    // look up it answers without touching the network: anything it had to say is
    // queued by the time the hook has run.
    while let Ok(msg) = rx.try_recv() {
        app.on_turn_msg(msg);
    }
    let toasts: Vec<String> = app.toasts.history().map(|t| t.display_body()).collect();
    assert!(
        !toasts.iter().any(|t| t.contains("no API key")),
        "the health check is about the endpoint the agent stayed on, got {toasts:?}"
    );
}

/// A switch queued before an adoption is superseded by the resume: it gives up
/// rather than landing on the resumed session, and the refused adoption leaves
/// the agent on the launch identity.
#[tokio::test]
async fn a_refused_resume_switch_restores_the_launch_identity_over_a_superseded_switch() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    save_refused_resume_session(&cwd, &mock.base_url);
    let mut app = startup_checks_app(mock.base_url.clone(), cwd.clone(), "local://test-model");
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    let mut probed = Vec::new();

    app.spawn_auto_resume();
    app.spawn_startup_checks();
    let loaded = drive_startup(&mut app, &mut rx, &mut probed, "auto-resume", |_, _| false)
        .await
        .expect("auto-resume reports what it found");
    // Queued on the agent's lock ahead of the adoption's own switch: neither
    // task runs until this test yields, and the adoption supersedes it.
    let agent = app.agent.clone();
    {
        let mut host = super::super::commands::TuiHost {
            app: &mut app,
            from_hub: false,
            hub_error: None,
        };
        hrdr_app::restore_session_provider(
            &mut host,
            agent,
            hrdr_app::PaneId::MAIN,
            "local",
            "other-model".to_string(),
            None,
        )
        .expect("the queued switch starts");
    }
    app.on_turn_msg(loaded);
    assert!(app.adoption_switch.is_some());

    drive_startup(
        &mut app,
        &mut rx,
        &mut probed,
        "the session_start hook",
        |_, _| session_start_model(&cwd).is_some(),
    )
    .await;
    assert!(app.adoption_switch.is_none());
    assert_eq!(
        app.agent.lock().await.model_ref().to_string(),
        "local://test-model",
        "the switch queued before the resume must not land after it"
    );
    assert_eq!(app.state().model.to_string(), "local://test-model");
    assert_eq!(app.state().base_url, mock.base_url);
    assert_eq!(app.state().usage.context_window, Some(MOCK_CONTEXT_WINDOW));
}

/// Only the completion carrying the adoption switch's own token releases the
/// startup checks it held, and it releases them whether the switch succeeded or
/// failed: the failed one here is `SwitchCompletion::default()`, a refusal with
/// no identity to put back. A completion for another switch leaves them held.
#[tokio::test]
async fn only_the_adoption_switch_s_own_completion_releases_the_startup_checks() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let mut app = startup_checks_app(mock.base_url.clone(), cwd.clone(), "local://test-model");
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    let mut probed = Vec::new();
    app.cancel_pending_auto_resume();
    app.adoption_switch = Some(7);
    app.spawn_startup_checks();
    assert!(app.deferred_startup_checks);

    app.on_turn_msg(TurnMsg::SwitchComplete(
        hrdr_app::PaneId::MAIN,
        6,
        hrdr_app::SwitchCompletion::default(),
    ));
    assert!(
        app.deferred_startup_checks,
        "another switch's completion leaves the startup checks held"
    );

    app.on_turn_msg(TurnMsg::SwitchComplete(
        hrdr_app::PaneId::MAIN,
        7,
        hrdr_app::SwitchCompletion::default(),
    ));
    assert!(app.adoption_switch.is_none());
    assert!(
        !app.deferred_startup_checks,
        "the adoption switch's failed completion releases the startup checks"
    );
    drive_startup(
        &mut app,
        &mut rx,
        &mut probed,
        "the context probe and the session_start hook",
        |_, probed| !probed.is_empty() && session_start_model(&cwd).is_some(),
    )
    .await;
    assert_eq!(session_start_model(&cwd).as_deref(), Some("test-model"));
}

/// Typing a prompt while the startup auto-resume lookup is in flight cancels it
/// and releases the startup checks it held, for the fresh session.
#[tokio::test]
async fn startup_checks_run_once_input_cancels_an_in_flight_auto_resume() {
    if no_user_shell() {
        return;
    }
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![MockReply::Text("fresh reply".into())]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let mut app = startup_checks_app(mock.base_url.clone(), cwd.clone(), "local://test-model");
    let mut rx = app.rx.take().expect("fresh app has its receiver");
    let mut probed = Vec::new();

    app.spawn_auto_resume();
    app.spawn_startup_checks();
    assert!(app.auto_resume_in_flight);
    assert!(app.deferred_startup_checks);

    app.submit_input("fresh prompt".to_string());
    assert!(!app.auto_resume_in_flight);
    assert!(
        !app.deferred_startup_checks,
        "input cancelling auto-resume starts the startup checks"
    );
    // The cancelled lookup still reports; its stale answer is applied (and
    // dropped) like any other message.
    while let Some(stale) = drive_startup(
        &mut app,
        &mut rx,
        &mut probed,
        "the context probe and the session_start hook",
        |_, probed| !probed.is_empty() && session_start_model(&cwd).is_some(),
    )
    .await
    {
        app.on_turn_msg(stale);
    }
    assert_eq!(session_start_model(&cwd).as_deref(), Some("test-model"));
    if app.running() {
        app.cancel_turn();
    }
}
