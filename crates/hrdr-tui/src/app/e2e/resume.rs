//! Resuming a session: the model and state it brings back, auto resume and
//! session names.

use super::*;

/// Model precedence without an explicit CLI `--model` (`explicit_model = false`):
/// **the session > env > config**.
///
/// `$HRDR_MODEL` / `config.toml` name the identity a **new** session starts on —
/// the default, not a pin. A session that already carries one (it was resumed, or
/// `/model` picked it) keeps it: the provider and the model are part of the
/// conversation, and resuming it brings BOTH back — identity and endpoint
/// together, not one half each. (An explicit CLI `--model` still takes precedence
/// on startup `auto_resume`; see
/// `auto_resume_with_explicit_model_keeps_the_cli_model_while_resuming_messages`.)
#[tokio::test]
async fn a_resumed_session_keeps_its_own_model_over_a_launch_flag() {
    for explicit_resume in [false, true] {
        let mut h = Harness::with_offline_zen(vec![]).await;
        h.app.state_mut().usage.context_window = Some(u32::MAX);
        // As if `$HRDR_MODEL` or `config.toml` set the default (`explicit_model = false`).
        h.app.state_mut().model = "chatgpt://gpt-5.5".parse().unwrap();

        let saved = hrdr_app::SessionState {
            cwd: h.app.current_cwd(),
            model: "zen://kimi-k2".parse().unwrap(),
            base_url: "https://saved.example/v1".into(),
            messages: vec![hrdr_agent::Message::system("sys")],
            transcript: vec![Entry::user("earlier")],
            usage: hrdr_app::SessionUsage {
                context_window: Some(u32::MAX),
                ..Default::default()
            },
            ..Default::default()
        };
        if explicit_resume {
            h.app
                .apply_session("old".to_string(), hrdr_app::Session::new(saved));
        } else {
            h.app.auto_resume_state(saved, "old".to_string());
        }
        // The chrome follows the agent, never leads it: let the repoint land.
        h.settle_switch().await;
        h.app.sync_panes();

        assert_eq!(
            h.app.state().model.to_string(),
            "zen://kimi-k2",
            "the session's identity wins, whole (explicit_resume={explicit_resume})"
        );
        // …and the agent — the thing doing the talking — went with it.
        let (provider, endpoint) = {
            let a = h.app.agent.lock().await;
            (a.provider_name().to_string(), a.endpoint_base_url())
        };
        assert_eq!(provider, "zen", "the agent is on the session's provider");
        assert_eq!(
            endpoint, OFFLINE_ENDPOINT,
            "pointed at that provider's endpoint, not the launch one"
        );
        assert_eq!(
            h.app.state().base_url,
            endpoint,
            "and the bar names the endpoint the agent is actually talking to"
        );
        // The conversation itself came back too.
        assert!(
            h.app
                .transcript()
                .iter()
                .any(|e| matches!(&e.kind, EntryKind::User(t) if t == "earlier")),
            "the saved transcript is restored"
        );
    }
}

/// The other half of the same rule: what `/model` picked is what a later resume
/// restores — a pick is the session's identity, and config/`$HRDR_MODEL` is only
/// the default for a session that hasn't got one (`explicit_model = false`).
#[tokio::test]
async fn a_model_pick_is_what_a_later_resume_restores() {
    // A pick is REMEMBERED (`apply_choice` → `record_last_model`), so it writes the
    // interactive last-used store — keep it away from the developer's real one.
    let _data_home = isolated_data_home();
    let mut h = Harness::with_offline_zen(vec![]).await;
    h.app
        .apply_model_choice_for_test("zen", "kimi-k2", Some(200_000));
    h.settle_switch().await;
    h.app.sync_panes();
    assert_eq!(
        h.app.state().model.to_string(),
        "zen://kimi-k2",
        "the pick is the session's identity"
    );

    // What the autosave writes: the identity in force, as picked.
    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: h.app.state().model.clone(),
        messages: vec![hrdr_agent::Message::system("sys")],
        ..Default::default()
    };

    // A LATER process, with a different config/`$HRDR_MODEL` default (`explicit_model = false`), resumes it.
    let mut h2 = Harness::with_offline_zen(vec![]).await;
    h2.app.state_mut().model = "chatgpt://gpt-5.5".parse().unwrap();
    h2.app.auto_resume_state(saved, "old".to_string());
    h2.settle_switch().await;
    h2.app.sync_panes();
    assert_eq!(
        h2.app.state().model.to_string(),
        "zen://kimi-k2",
        "the pick came back — config/$HRDR_MODEL is a new session's default, not a pin"
    );
}

/// Startup `auto_resume` without an explicit CLI `--model` keeps the existing
/// behaviour: the resumed session's saved model and provider take over.
#[tokio::test]
async fn auto_resume_without_explicit_model_adopts_the_resumed_sessions_saved_model() {
    let _env = shared_data_home();
    let cwd = tempfile::tempdir().unwrap();
    let mut config = hrdr_agent::AgentConfig {
        cwd: cwd.path().to_path_buf(),
        model: "agy://gemini-4-neon-high".parse().unwrap(),
        ..Default::default()
    };
    config.providers.insert(
        "agy".to_string(),
        hrdr_agent::ProviderConfig {
            kind: Some(hrdr_agent::ProviderProtocol::Acp),
            command: Some("nonexistent-fake-agy-binary".to_string()),
            args: vec!["acp".to_string()],
            ..Default::default()
        },
    );
    offline_zen(&mut config);
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        ..Default::default()
    };
    let mut app = App::new_with_explicit_model(config, ui, TEST_LOGO, false).unwrap();

    let saved = hrdr_app::SessionState {
        cwd: app.current_cwd(),
        model: "zen://kimi-k2".parse().unwrap(),
        base_url: "https://saved.example/v1".into(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("earlier question"),
            hrdr_agent::Message::assistant("earlier answer"),
        ],
        transcript: vec![Entry::user("earlier question")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(131_072),
            ..Default::default()
        },
        ..Default::default()
    };

    app.auto_resume_state(saved, "saved-default".to_string());
    // Wait for the async provider switch task to post `TurnMsg::Identity`.
    while let Some(msg) = app.rx.as_mut().unwrap().recv().await {
        let done = matches!(msg, TurnMsg::Identity(..));
        app.on_turn_msg(msg);
        if done {
            break;
        }
    }
    app.sync_panes();

    assert_eq!(
        app.state().model.to_string(),
        "zen://kimi-k2",
        "auto_resume without --model adopts the resumed session's saved model"
    );
    let (provider, model, msg_count) = {
        let a = app.agent.lock().await;
        (
            a.provider_name().to_string(),
            a.model_name(),
            a.messages_owned().len(),
        )
    };
    assert_eq!(provider, "zen");
    assert_eq!(model, "kimi-k2");
    assert_eq!(msg_count, 3);
}

/// Startup `auto_resume` with an explicit CLI `--model` (including ACP models
/// such as `agy://gemini-4-neon-high`) resumes the session's messages and
/// transcript while preserving the CLI-specified model, context window, and
/// status bar chrome. Manual `/resume` still adopts the selected session's
/// saved model.
#[tokio::test]
async fn auto_resume_with_explicit_model_keeps_the_cli_model_while_resuming_messages() {
    let _env = shared_data_home();
    let cwd = tempfile::tempdir().unwrap();
    let mut config = hrdr_agent::AgentConfig {
        cwd: cwd.path().to_path_buf(),
        model: "agy://gemini-4-neon-high".parse().unwrap(),
        context_window: Some(524_288),
        ..Default::default()
    };
    config.providers.insert(
        "agy".to_string(),
        hrdr_agent::ProviderConfig {
            kind: Some(hrdr_agent::ProviderProtocol::Acp),
            command: Some("nonexistent-fake-agy-binary".to_string()),
            args: vec!["acp".to_string()],
            ..Default::default()
        },
    );
    offline_zen(&mut config);
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        ..Default::default()
    };
    let mut app = App::new_with_explicit_model(config, ui, TEST_LOGO, true).unwrap();

    let saved = hrdr_app::SessionState {
        cwd: app.current_cwd(),
        model: "deepseek://deepseek-v4-flash".parse().unwrap(),
        base_url: "https://api.deepseek.com/v1".into(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("earlier question"),
            hrdr_agent::Message::assistant("earlier answer"),
        ],
        transcript: vec![Entry::user("earlier question")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(131_072),
            ..Default::default()
        },
        ..Default::default()
    };

    app.auto_resume_state(saved, "deepseek-prev".to_string());
    app.sync_panes();

    assert_eq!(
        app.state().model.to_string(),
        "agy://gemini-4-neon-high",
        "explicit --model wins over the auto-resumed session's saved model"
    );
    assert_eq!(
        app.state().usage.context_window,
        Some(524_288),
        "preserved CLI model keeps its own context window rather than deepseek's"
    );
    let (provider, model, messages) = {
        let a = app.agent.lock().await;
        (
            a.provider_name().to_string(),
            a.model_name(),
            a.messages_owned(),
        )
    };
    assert_eq!(provider, "agy", "agent stays on the CLI ACP provider");
    assert_eq!(
        model, "gemini-4-neon-high",
        "agent stays on the CLI ACP model"
    );
    assert_eq!(messages.len(), 3, "resumed session's messages are loaded");
    assert_eq!(messages[1].content.as_deref(), Some("earlier question"));
    assert_eq!(messages[2].content.as_deref(), Some("earlier answer"));
    assert!(
        app.transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t == "earlier question")),
        "resumed session's transcript is restored"
    );
    let chrome = app.registry.with(|v| {
        v.iter()
            .find(|e| e.key == hrdr_agent::MAIN_KEY)
            .map(|e| (e.provider.clone(), e.model.clone(), e.usage.context_window))
    });
    assert_eq!(
        chrome,
        Some((
            Some("agy".to_string()),
            "gemini-4-neon-high".to_string(),
            Some(524_288),
        )),
        "status bar chrome reflects the preserved CLI model"
    );

    // Manual `/resume` still adopts the explicitly selected session's model,
    // even when the process was launched with `--model`.
    let manual = hrdr_app::SessionState {
        cwd: app.current_cwd(),
        model: "zen://kimi-k2".parse().unwrap(),
        base_url: "https://saved.example/v1".into(),
        messages: vec![hrdr_agent::Message::system("sys")],
        transcript: vec![Entry::user("manual pick")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(200_000),
            ..Default::default()
        },
        ..Default::default()
    };
    app.apply_session("manual".to_string(), hrdr_app::Session::new(manual));
    while let Some(msg) = app.rx.as_mut().unwrap().recv().await {
        let done = matches!(msg, TurnMsg::Identity(..));
        app.on_turn_msg(msg);
        if done {
            break;
        }
    }
    app.sync_panes();
    assert_eq!(
        app.state().model.to_string(),
        "zen://kimi-k2",
        "manual /resume still adopts the selected session's saved model"
    );
}

/// An attachment whose stored bytes are gone is dropped on resume — and the user
/// is TOLD, by name and by reason. Dropping it silently would leave the message's
/// own "--- Attached files ---" block naming an image the model cannot see, which
/// is worse than never having attached it.
#[tokio::test]
async fn a_resume_reports_an_attachment_it_could_not_restore() {
    let mut h = Harness::new(vec![]).await;
    let mut saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        messages: vec![hrdr_agent::Message::user(
            "what is this\n\n--- Attached files ---\nImage 1: gone.png\n",
        )],
        ..Default::default()
    };
    // What `Session::load_path` hands over when a blob could not be read back.
    saved.attachment_losses = vec![hrdr_agent::AttachmentLoss {
        filename: "gone.png".into(),
        reason: hrdr_agent::AttachmentLossReason::Missing,
    }];

    h.app.auto_resume_state(saved, "old".to_string());

    assert!(
        h.app.toasts.history().any(|t| {
            t.body.contains("attachment not restored")
                && t.body.contains("gone.png")
                && t.body.contains("its stored copy is missing")
        }),
        "the loss reaches the user, naming the file and why: {:?}",
        h.app
            .toasts
            .history()
            .map(|t| t.body.clone())
            .collect::<Vec<_>>()
    );
}

/// A session whose provider isn't usable HERE (unknown, or its key is gone) is the one
/// case a resume cannot honour: the agent stays where it is — talking to an endpoint
/// that works — and says so. It never silently sends the conversation somewhere it
/// cannot go.
#[tokio::test]
async fn a_session_on_an_unusable_provider_stays_put_and_says_so() {
    let mut h = Harness::new(vec![]).await;
    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: "nowhere://ghost".parse().unwrap(),
        messages: vec![hrdr_agent::Message::system("sys")],
        ..Default::default()
    };
    h.app.auto_resume_state(saved, "old".to_string());

    assert!(
        h.app.toasts.history().any(
            |t| t.body.contains("this session ran on provider 'nowhere'")
                && t.body.contains("staying on the current endpoint")
        ),
        "the failure is reported via the toast stack"
    );
    let provider = h.app.agent.lock().await.provider_name().to_string();
    assert_eq!(provider, "local", "the agent did not move");
}

/// A pre-`provider://model` session file names a model and NO provider. "This model"
/// means: on the provider in force — which, at a resume, is still the launch identity's.
#[tokio::test]
async fn a_legacy_session_lands_its_model_on_the_provider_in_force() {
    let mut h = Harness::with_offline_zen(vec![]).await;
    // As if `hrdr --model zen://kimi-k2` — the provider in force at the resume.
    h.app.state_mut().model = "zen://kimi-k2".parse().unwrap();

    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: "local://legacy-model".parse().unwrap(),
        provider_unset: true,
        messages: vec![hrdr_agent::Message::system("sys")],
        ..Default::default()
    };
    h.app.auto_resume_state(saved, "old".to_string());
    h.settle_switch().await;
    h.app.sync_panes();

    assert_eq!(
        h.app.state().model.to_string(),
        "zen://legacy-model",
        "the session's model, on the provider in force"
    );
}

/// A conversation's **provider is part of the conversation**: resuming one repoints
/// the agent to it, so the agent is talking to the provider the status bar names.
///
/// Regression: resume adopted the session's model name and provider label into the
/// display and told the agent only the model, leaving it pointed at the endpoint the
/// process launched with. A session saved on zen, resumed in a process whose config
/// defaults to OpenAI, showed `zen/deepseek-…` on the bar and sent the request to
/// api.openai.com — where that model does not exist and there is no key. The bar
/// said one thing; the socket did another.
#[tokio::test]
async fn resuming_a_session_repoints_the_agent_to_its_provider() {
    let mut h = Harness::with_offline_zen(vec![]).await;
    h.app.state_mut().usage.context_window = Some(u32::MAX);

    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: "zen://deepseek-v4-flash".parse().unwrap(),
        messages: vec![hrdr_agent::Message::system("sys")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(u32::MAX),
            ..Default::default()
        },
        ..Default::default()
    };
    h.app.auto_resume_state(saved, "old".to_string());
    // The switch takes the agent lock, so it lands on its own task.
    for _ in 0..20 {
        if h.app
            .agent
            .try_lock()
            .is_some_and(|a| a.provider_name() == "zen")
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // The agent itself — not a display copy — is on the session's provider and
    // model. It publishes its own chrome, so what the bar reads is what it is
    // pointed at, and the two cannot disagree.
    let (model, provider, base_url) = {
        let a = h.app.agent.lock().await;
        (
            a.model_name(),
            a.provider_name().to_string(),
            a.endpoint_base_url(),
        )
    };
    assert_eq!(
        model, "deepseek-v4-flash",
        "the agent runs the session's model"
    );
    assert_eq!(provider, "zen", "and is on the session's provider");
    assert_eq!(
        base_url, OFFLINE_ENDPOINT,
        "and is pointed at that provider's endpoint, not the one it launched on"
    );

    h.app.sync_panes();
    assert_eq!(
        h.app.state().model.to_string(),
        "zen://deepseek-v4-flash",
        "the bar names the identity the agent is actually talking to"
    );
}

#[tokio::test]
async fn resumed_history_is_never_compacted_by_the_launch_provider() {
    let mut h =
        Harness::with_offline_zen(vec![MockReply::Text("must not be requested".into())]).await;
    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: "zen://pro".parse().unwrap(),
        messages: vec![
            hrdr_agent::Message::system("saved system"),
            hrdr_agent::Message::user("b".repeat(200_000)),
            hrdr_agent::Message::assistant("resumed provider B answer"),
        ],
        usage: hrdr_app::SessionUsage {
            context_window: Some(1),
            ..Default::default()
        },
        ..Default::default()
    };

    h.app.auto_resume_state(saved, "provider-b".to_string());
    h.settle_switch().await;

    assert_eq!(h._mock.request_count(), 0, "provider A received no request");
    assert_eq!(
        h.app.agent.lock().await.model_ref().to_string(),
        "zen://pro"
    );
}

#[tokio::test]
async fn resumed_different_unknown_identity_clears_the_outgoing_context_window() {
    let mock = MockServer::start(vec![]).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = AgentConfig {
        base_url: mock.base_url.clone(),
        model: "local://test-model".parse().unwrap(),
        cwd: tmp.path().to_path_buf(),
        context_window: Some(1_000_000),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    config.providers.insert(
        "unknown-window".to_string(),
        hrdr_agent::ProviderConfig {
            base_url: "http://127.0.0.1:1/v1".to_string(),
            remote: Some(false),
            ..Default::default()
        },
    );
    let ui = hrdr_app::UiConfig {
        auto_resume: false,
        ..Default::default()
    };
    let env = shared_data_home();
    let mut app = App::new(config, ui, TEST_LOGO).unwrap();
    let rx = app.rx.take().expect("fresh app has its receiver");
    let mut h = Harness {
        app,
        rx,
        _mock: mock,
        _tmp: tmp,
        _env: env,
    };
    assert_eq!(
        h.app
            .registry
            .usage(hrdr_agent::MAIN_KEY)
            .unwrap()
            .context_window,
        Some(1_000_000)
    );
    h.app.agent.lock().await.set_context_window(None);
    assert_eq!(
        h.app
            .registry
            .usage(hrdr_agent::MAIN_KEY)
            .unwrap()
            .context_window,
        None,
        "the agent clears its live registry projection"
    );
    h.app.agent.lock().await.set_context_window(Some(1_000_000));

    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: "unknown-window://never-catalogued-model".parse().unwrap(),
        messages: vec![hrdr_agent::Message::system("saved system")],
        usage: hrdr_app::SessionUsage {
            context_window: None,
            ..Default::default()
        },
        ..Default::default()
    };
    h.app.auto_resume_state(saved, "unknown-window".to_string());
    h.settle_switch().await;
    h.app.sync_panes();

    assert_eq!(h.app.agent.lock().await.context_window(), None);
    assert_eq!(
        h.app
            .registry
            .usage(hrdr_agent::MAIN_KEY)
            .unwrap()
            .context_window,
        None
    );
    assert_eq!(h.app.state().usage.context_window, None);
}

#[tokio::test]
async fn resumed_session_normalizes_the_goal_before_adoption() {
    let mut h = Harness::new(vec![]).await;
    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        messages: vec![hrdr_agent::Message::system("saved system")],
        goal: Some(hrdr_agent::Goal {
            status: hrdr_agent::GoalStatus::Paused,
            content: " \u{1b}finish\r\n\tthe 日本語 audit\u{85} ".to_string(),
        }),
        ..Default::default()
    };

    h.app
        .auto_resume_state(saved, "normalized-content".to_string());

    {
        let state = h.app.state();
        let goal = state.goal.as_ref().expect("the goal is kept");
        assert_eq!(goal.status, hrdr_agent::GoalStatus::Paused);
        assert_eq!(goal.content, "finish\n\tthe 日本語 audit");
    }

    let goal = h.app.goal.lock().unwrap().clone();
    assert_eq!(
        goal.map(|g| g.content).as_deref(),
        Some("finish\n\tthe 日本語 audit"),
        "the normalized goal is shared"
    );
}

/// A saved goal with nothing left once normalized is dropped on resume rather
/// than adopted as an empty goal.
#[tokio::test]
async fn a_resumed_goal_with_no_content_left_is_dropped() {
    let mut h = Harness::new(vec![]).await;
    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        messages: vec![hrdr_agent::Message::system("saved system")],
        goal: Some(hrdr_agent::Goal::new(
            "\u{1b}\r\u{1}\u{85}\u{9f}".to_string(),
        )),
        ..Default::default()
    };

    h.app.auto_resume_state(saved, "empty-goal".to_string());

    assert_eq!(h.app.state().goal, None);
    assert_eq!(*h.app.goal.lock().unwrap(), None);
}

/// A resume onto a model whose window nothing derives — no configured window, no
/// catalog entry, an endpoint that does not answer — keeps the window its session
/// saved, on the pane and on the agent.
#[tokio::test]
async fn resumed_different_identity_falls_back_to_its_saved_window_when_none_derives() {
    let mut h = Harness::with_offline_zen(vec![]).await;
    h.app.state_mut().usage.context_window = Some(1_000_000);
    h.app.agent.lock().await.set_context_window(Some(1_000_000));
    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: "zen://pro".parse().unwrap(),
        messages: vec![hrdr_agent::Message::system("saved system")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(4_096),
            ..Default::default()
        },
        ..Default::default()
    };

    h.app
        .auto_resume_state(saved, "small-provider-b".to_string());
    h.settle_switch().await;
    h.app.sync_panes();

    assert_eq!(h.app.state().usage.context_window, Some(4_096));
    assert_eq!(h.app.agent.lock().await.context_window(), Some(4_096));
}

/// The same rule with the launch identity coming from the config file (or a provider
/// preset's default) instead of a flag: a resumed session outranks it too.
#[tokio::test]
async fn a_config_default_yields_to_the_session_as_well() {
    for explicit_resume in [false, true] {
        let mut h = Harness::with_offline_zen(vec![]).await;
        h.app.state_mut().model = "local://from-config".parse().unwrap();

        let saved = hrdr_app::SessionState {
            cwd: h.app.current_cwd(),
            model: "zen://pro".parse().unwrap(),
            messages: vec![hrdr_agent::Message::system("sys")],
            ..Default::default()
        };
        if explicit_resume {
            h.app
                .apply_session("old".to_string(), hrdr_app::Session::new(saved));
        } else {
            h.app.auto_resume_state(saved, "old".to_string());
        }

        assert_eq!(
            h.app.state().model.to_string(),
            "zen://pro",
            "session beats config, whole (explicit_resume={explicit_resume})"
        );
    }
}

/// Session chrome — the welcome banner, "resumed session …", "session saved
/// as …" — is regenerated on every launch and every resume, so it is never
/// persisted.
///
/// Regression: notices were saved with the transcript, so each resume restored
/// the previous run's notices *and* appended a fresh one. Ten resumes, ten
/// stacked "resumed session" lines.
#[tokio::test]
async fn resume_notices_do_not_accumulate() {
    let _data_home = isolated_data_home();

    let mut h = Harness::new(vec![MockReply::Text("ok".into())]).await;
    h.submit("hi").await;
    // The save is written off-thread; the first load below must see the
    // turn's save (the mint alone filed the session under the pre-sync cwd).
    h.save_drain().await;
    let id = h.app.state().id.clone().expect("session saved");
    let cwd = h.app.current_cwd();

    let notices = |app: &App| {
        app.transcript()
            .iter()
            .filter(|e| matches!(e.kind, EntryKind::Notice(_)))
            .count()
    };
    let saved_notices = |id: &str, cwd: &str| {
        hrdr_app::Session::load(cwd, id, true)
            .unwrap()
            .state
            .transcript
            .iter()
            .filter(|e| matches!(e.kind, EntryKind::Notice(_)))
            .count()
    };
    assert_eq!(saved_notices(&id, &cwd), 0, "no chrome written");

    // Resume the session repeatedly, autosaving each time as a real run would.
    for round in 1..=3 {
        let session = hrdr_app::Session::load(&cwd, &id, true).unwrap();
        h.app.apply_session(id.clone(), session);
        h.app.autosave();
        // The resume's autosave is written off-thread; wait for it before
        // reading the file back.
        h.save_drain().await;

        assert_eq!(
            saved_notices(&id, &cwd),
            0,
            "round {round}: chrome must never reach disk"
        );
        // The live transcript shows this resume's notices, not a pile of them.
        assert!(
            notices(&h.app) <= 3,
            "round {round}: {} notices on screen — they are accumulating",
            notices(&h.app)
        );
    }

    // The conversation itself is untouched by all that resuming.
    let user_msgs = h
        .app
        .transcript()
        .iter()
        .filter(|e| matches!(&e.kind, EntryKind::User(t) if t == "hi"))
        .count();
    assert_eq!(user_msgs, 1, "the conversation is not duplicated");
}

/// `/clear` (and its aliases `/new`, `/reset`) take an optional name for the
/// fresh session, so it saves under that name instead of the auto-derived one
/// (the directory's basename by default; this test pins `msg` to name from the
/// first message).
#[tokio::test]
async fn clear_and_new_take_a_session_name() {
    let _data_home = isolated_data_home();

    let mut h = Harness::new(vec![
        MockReply::Text("ok".into()),
        MockReply::Text("ok".into()),
    ])
    .await;
    // This test contrasts a name taken from the first message with `/clear` and
    // `/new`, so pin that policy (the shipped default names from the directory).
    h.app.cfg.session_naming = hrdr_agent::SessionNaming::Msg;
    h.submit("first message").await;
    assert_eq!(
        h.app.state().name,
        "first message",
        "name derived from the message"
    );

    // Bare `/clear` starts an unnamed session.
    h.type_str("/clear");
    h.press(KeyCode::Enter);
    assert!(h.app.state().name.is_empty(), "no name yet");
    assert!(
        h.app.state().id.is_none(),
        "detached from the old session file"
    );

    // `/new <name>` — the alias — names it up front.
    h.type_str("/new Project X");
    h.press(KeyCode::Enter);
    assert_eq!(h.app.state().name, "Project X");
    assert!(
        h.app.state().id.is_none(),
        "id assigned on first save, not now"
    );

    // The next turn's autosave writes it under that name, slugified.
    h.submit("second message").await;
    assert_eq!(
        h.app.state().name,
        "Project X",
        "the name survives the turn"
    );
    assert_eq!(
        h.app.state().id.as_deref(),
        Some("project-x"),
        "file id from the name"
    );
    let cwd = h.app.current_cwd();
    assert_eq!(
        hrdr_app::Session::load(&cwd, "project-x", true)
            .unwrap()
            .state
            .name,
        "Project X",
        "the named session is on disk"
    );
}

/// A rename the model asked for lands on the next turn save — unless the user
/// set the name, in which case it is pinned.
#[tokio::test]
async fn a_pending_agent_rename_applies_only_to_an_auto_named_session() {
    let mut h = Harness::new(vec![]).await;
    h.app.state_mut().name = "first message".into();
    h.app.state_mut().named_by_user = false;
    h.app.session_name.lock().unwrap().pending = Some("release checks".into());
    h.app
        .sync_and_enqueue_turn_save(vec![], "/tmp/x".into(), None);
    assert_eq!(h.app.state().name, "release checks");

    h.app.state_mut().name = "mine".into();
    h.app.state_mut().named_by_user = true;
    h.app.session_name.lock().unwrap().pending = Some("theirs".into());
    h.app
        .sync_and_enqueue_turn_save(vec![], "/tmp/x".into(), None);
    assert_eq!(h.app.state().name, "mine");
}

/// The main agent is actually given the tool, and a resumed user-named session
/// arrives with the tool's pin already set (the startup auto-resume path, not
/// just `/resume`).
#[tokio::test]
async fn the_rename_tool_is_registered_and_a_resumed_pin_follows_it() {
    let mut h = Harness::new(vec![]).await;
    {
        let agent = h.app.agent.try_lock().unwrap();
        assert!(
            agent
                .tools()
                .iter()
                .any(|(name, _)| name == "session_rename"),
            "the interactive main agent must hold the tool"
        );
    }

    let mut state = h.app.state().clone();
    state.name = "mine".into();
    state.named_by_user = true;
    // A rename requested for the session we are leaving must not survive the
    // adoption and land on the resumed one.
    h.app.session_name.lock().unwrap().pending = Some("stale".into());
    let generation = h.app.session_name.lock().unwrap().generation;
    h.app.auto_resume_state(state, "resumed".into());
    {
        let cell = h.app.session_name.lock().unwrap();
        assert!(
            cell.named_by_user,
            "a resumed user-named session pins the tool"
        );
        assert!(cell.pending.is_none(), "a stale rename does not carry over");
        assert!(
            cell.generation > generation,
            "adopting a session bumps the generation a deferred reset captured"
        );
    }

    // The other direction: a resumed auto-named session unpins it.
    let mut state = h.app.state().clone();
    state.name = "auto".into();
    state.named_by_user = false;
    h.app.auto_resume_state(state, "auto".into());
    assert!(!h.app.session_name.lock().unwrap().named_by_user);
}

/// `/clear` starts an auto-named session again, so the pin it inherited must go
/// with the session it belonged to.
#[tokio::test]
async fn clear_unpins_the_session_name() {
    let mut h = Harness::new(vec![]).await;
    h.app.state_mut().named_by_user = true;
    {
        let mut cell = h.app.session_name.lock().unwrap();
        cell.named_by_user = true;
        cell.pending = Some("stale".into());
    }

    h.app.clear_all();

    assert!(!h.app.state().named_by_user);
    let cell = h.app.session_name.lock().unwrap();
    assert!(!cell.named_by_user);
    assert!(
        cell.pending.is_none(),
        "a stale rename is cleared with the session"
    );
}

/// A `/clear` whose reset runs later (the spawned branch) must not unpin a name
/// set in between, nor drop the rename that came with it.
#[tokio::test]
async fn a_deferred_clear_reset_does_not_unpin_a_newer_name() {
    let mut h = Harness::new(vec![]).await;
    // Observable proof that the spawned clear ran: it clears this history.
    assert!(
        h.app
            .with_agent(|a| a.set_messages(vec![hrdr_agent::Message::user("seed")]))
            .is_some(),
        "the seed must land, or the clear has nothing observable to remove"
    );

    // Hold the agent lock so `clear_all` takes its spawned branch.
    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app.clear_all();

    // The name lands while the reset is still waiting for the lock.
    {
        let mut cell = h.app.session_name.lock().unwrap();
        cell.named_by_user = true;
        cell.pending = Some("kept".into());
        cell.generation = cell.generation.wrapping_add(1);
    }

    drop(guard);
    // Wait for the spawned task to acquire the lock and run its (skipped)
    // reset, rather than sleeping for a fixed time.
    let mut cleared = false;
    for _ in 0..400 {
        if h.app
            .agent
            .try_lock()
            .map(|a| {
                !a.messages()
                    .iter()
                    .any(|m| m.role == hrdr_agent::MessageRole::User)
            })
            .unwrap_or(false)
        {
            cleared = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(cleared, "the spawned clear did run");

    let cell = h.app.session_name.lock().unwrap();
    assert!(
        cell.named_by_user,
        "a deferred reset must not unpin a newer name"
    );
    assert_eq!(cell.pending.as_deref(), Some("kept"));
}

/// The other half of the interlock: with nothing pinned in between, the
/// deferred `/clear` reset does unpin the old name.
#[tokio::test]
async fn a_deferred_clear_reset_unpins_when_nothing_changed() {
    let mut h = Harness::new(vec![]).await;
    {
        let mut cell = h.app.session_name.lock().unwrap();
        cell.named_by_user = true;
        cell.pending = Some("stale".into());
    }

    let agent = h.app.agent.clone();
    let guard = agent.lock().await;
    h.app.clear_all();
    drop(guard);

    let mut unpinned = false;
    for _ in 0..400 {
        let done = {
            let cell = h.app.session_name.lock().unwrap();
            !cell.named_by_user && cell.pending.is_none()
        };
        if done {
            unpinned = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        unpinned,
        "the deferred reset must unpin an unchanged name and drop its pending rename"
    );
}

/// A tampered `read_only: false` in a session file cannot widen a resume under a
/// read-only profile/config, and a write-capable config derives its own value
/// from the config rather than a stale flag in the file.
#[tokio::test]
async fn a_resumed_session_read_only_comes_from_the_launch_config_not_the_file() {
    let _data_home = isolated_data_home();
    let mut writer = Harness::new(vec![MockReply::Text("ok".to_string())]).await;
    writer.submit("hello").await;
    writer.save_drain().await;
    let id = writer.app.state().id.clone().expect("session saved");
    let cwd = writer.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &id);
    writer.app.active_lock = None;
    let mut saved = hrdr_app::Session::load_path(&path, true).unwrap();
    saved.state.read_only = false;
    saved.save_to_path(&path, true).unwrap();

    let mut read_only = Harness::build(vec![], 50, hrdr_tools::SandboxMode::None, true).await;
    read_only.app.resume_locked_path(id.clone(), &path);
    read_only.app.sync_panes();
    assert!(
        read_only.app.state().read_only,
        "a read-only config derives read_only: true, not the file's tampered false"
    );
    assert!(
        read_only.app.agent.lock().await.read_only(),
        "the resumed read-only agent holds no write tools"
    );
    let persisted = hrdr_app::Session::load_path(&path, true).unwrap();
    assert!(
        persisted.state.read_only,
        "resume immediately persists the corrected read_only: true over the file's false"
    );
    read_only.app.active_lock = None;

    saved.state.read_only = true;
    saved.save_to_path(&path, true).unwrap();
    let mut writable = Harness::new(vec![]).await;
    writable.app.resume_locked_path(id, &path);
    writable.app.sync_panes();
    assert!(
        !writable.app.state().read_only,
        "a write-capable config derives read_only: false from the config"
    );
    let persisted = hrdr_app::Session::load_path(&path, true).unwrap();
    assert!(
        !persisted.state.read_only,
        "writable resume immediately clears the stale read_only: true on disk"
    );
    writable.app.active_lock = None;
}

/// A fresh read-only TUI session initializes and persists `read_only: true`, so
/// another writer's check sees the live read-only lock correctly.
#[tokio::test]
async fn a_fresh_read_only_session_persists_read_only_true() {
    let _data_home = isolated_data_home();
    let mut h = Harness::build(
        vec![MockReply::Text("ok".to_string())],
        50,
        hrdr_tools::SandboxMode::None,
        true,
    )
    .await;
    assert!(h.app.state().read_only, "fresh read-only state");
    h.submit("hello").await;
    h.save_drain().await;
    let id = h.app.state().id.clone().expect("session saved");
    let cwd = h.app.current_cwd();
    let path = hrdr_app::session_file_path(&cwd, &id);
    let saved = hrdr_app::Session::load_path(&path, true).expect("load saved session");
    assert!(
        saved.state.read_only,
        "fresh read-only session persisted read_only: true"
    );
    h.app.active_lock = None;
}

/// Switching away from a session that has a live rebuilt restored sub-agent
/// drops its registry entry, `BackgroundTask` row, and lingering worker handle
/// cleanly, while adopting the same session again keeps it intact.
#[tokio::test]
async fn switching_sessions_drops_live_rebuilt_restored_subagents() {
    let _data_home = isolated_data_home();

    let mut a = Harness::new(vec![MockReply::Text("ready a".to_string())]).await;
    a.submit("hello a").await;
    a.save_drain().await;
    let id_a = a.app.state().id.clone().expect("session A saved");
    let cwd_a = a.app.current_cwd();
    let path_a = hrdr_app::session_file_path(&cwd_a, &id_a);
    a.app.active_lock = None;

    let mut c = Harness::new(vec![MockReply::Text("ready c".to_string())]).await;
    c.submit("hello c").await;
    c.save_drain().await;
    let id_c = c.app.state().id.clone().expect("session C saved");
    let cwd_c = c.app.current_cwd();
    let path_c = hrdr_app::session_file_path(&cwd_c, &id_c);
    c.app.active_lock = None;

    let mut b = Harness::new(vec![]).await;
    let base_url = b.app.state().base_url.clone();
    let model = b.app.state().model.clone();

    let sub_dir = hrdr_app::child_transcript_dir(&cwd_a, &id_a);
    std::fs::create_dir_all(&sub_dir).unwrap();
    std::fs::write(
        sub_dir.join("000-explore.jsonl"),
        "{\"t\":\"start\",\"model\":\"m\",\"label\":\"explorer\",\"prompt\":\"audit\"}\n\
         {\"t\":\"text\",\"chunk\":\"done\"}\n\
         {\"t\":\"end\",\"status\":\"ok\",\"bytes\":4}\n",
    )
    .unwrap();
    let snap_path = sub_dir.join("000-explore.json");
    let snap_state = hrdr_agent::SessionState {
        name: "explorer".into(),
        read_only: true,
        model: model.clone(),
        base_url: base_url.clone(),
        cwd: cwd_a.clone(),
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
        spawn_bg_id: 11,
        label: "explorer".to_string(),
        profile: None,
        transcript_dir: hrdr_agent::SessionRelativePath::subagent_dir(&id_a),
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
    let mut session_a = hrdr_app::Session::load_path(&path_a, true).unwrap();
    session_a.state.subagent_runs = vec![run];
    session_a.save_to_path(&path_a, true).unwrap();

    // Adopt session A: restored run comes back live with a bg_id and BackgroundTask row.
    b.app.resume_locked_path(id_a.clone(), &path_a);
    b.app.sync_panes();
    let (live_key, bg_id) = b
        .app
        .registry
        .with(|entries| {
            entries
                .iter()
                .find(|e| e.restored.is_some() && e.agent.is_some())
                .and_then(|e| Some((e.key, e.bg_id?)))
        })
        .expect("session A restored run should be live");
    assert!(
        b.app
            .background_tasks
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.id == bg_id),
        "live rebuilt restored run should have a BackgroundTask row"
    );
    assert_eq!(
        b.app.agent.lock().await.bg_handle_count(),
        1,
        "live rebuilt restored run should register its worker handle"
    );

    // Re-restoring session A is idempotent: same key and bg_id, no duplicates.
    b.app.restore_subagent_rows();
    b.app.sync_panes();
    let still_same = b.app.registry.with(|entries| {
        entries
            .iter()
            .filter(|e| e.restored.is_some() && e.agent.is_some())
            .map(|e| (e.key, e.bg_id))
            .collect::<Vec<_>>()
    });
    assert_eq!(
        still_same,
        vec![(live_key, Some(bg_id))],
        "re-adopting the same session must keep the live rebuilt run without duplicating"
    );

    // Switch to session C (which does not carry session A's run):
    // entry, BackgroundTask row, pane, and worker handle must all be dropped,
    // while something else holds the agent too.
    let holder = b.app.agent.clone();
    let guard = holder.lock().await;
    b.app.resume_locked_path(id_c, &path_c);
    drop(guard);
    b.app.sync_panes();
    assert!(
        b.app.panes.subs().is_empty(),
        "stale restored sub-agent pane must be removed after switching sessions"
    );
    assert!(
        b.app
            .registry
            .with(|entries| entries.iter().all(|e| e.key != live_key)),
        "stale live rebuilt restored entry must be removed from registry"
    );
    assert!(
        b.app
            .background_tasks
            .lock()
            .unwrap()
            .iter()
            .all(|t| t.id != bg_id),
        "stale BackgroundTask row must be removed after switching sessions"
    );
    assert_eq!(
        b.app.agent.lock().await.bg_handle_count(),
        0,
        "stale worker handle must be aborted and removed from bg_handles"
    );
}

/// A run `agent_release` released stays gone across a resume: only the
/// unreleased run comes back into the panel, while the released run's record
/// and transcript stay on disk.
#[tokio::test]
async fn released_subagent_runs_are_not_restored_on_resume() {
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

    let dir = hrdr_app::child_transcript_dir(&cwd, &id);
    std::fs::create_dir_all(&dir).unwrap();
    for stem in ["000-kept", "001-released"] {
        std::fs::write(
            dir.join(format!("{stem}.jsonl")),
            format!(
                "{{\"t\":\"start\",\"model\":\"model\",\"label\":\"{stem}\",\"prompt\":\"go\"}}\n\
                 {{\"t\":\"text\",\"chunk\":\"done {stem}\"}}\n"
            ),
        )
        .unwrap();
    }
    let kept = hrdr_agent::PersistedSubagentRun {
        spawn_bg_id: 3,
        label: "kept".to_string(),
        transcript_dir: hrdr_agent::SessionRelativePath::subagent_dir(&id),
        transcript_stem: "000-kept".to_string(),
        ..Default::default()
    };
    let released = hrdr_agent::PersistedSubagentRun {
        spawn_bg_id: 4,
        label: "released".to_string(),
        transcript_dir: hrdr_agent::SessionRelativePath::subagent_dir(&id),
        transcript_stem: "001-released".to_string(),
        released: true,
        ..kept.clone()
    };
    let mut session = hrdr_app::Session::load_path(&path, true).unwrap();
    session.state.subagent_runs = vec![kept, released];
    session.save_to_path(&path, true).unwrap();

    let mut b = Harness::new(vec![]).await;
    b.app.resume_locked_path(id, &path);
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
        vec!["kept".to_string()],
        "only the unreleased run comes back after resume"
    );
    assert!(
        dir.join("001-released.jsonl").exists(),
        "the released run's transcript stays on disk"
    );
}

/// Deferred startup leaves `auto_resume` pending until `spawn_auto_resume`
/// runs on a background blocking task, renders the `"resuming session…"`
/// indicator while in flight, adopts the latest session + open-lock on
/// arrival, and preserves an explicit CLI `--model`.
#[tokio::test]
async fn async_auto_resume_adopts_latest_session_and_preserves_explicit_model() {
    let _data_home = isolated_data_home();
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let cwd_str = cwd.display().to_string();

    let saved = hrdr_app::SessionState {
        name: "Saved Session".into(),
        cwd: cwd_str.clone(),
        model: "deepseek://deepseek-v4-flash".parse().unwrap(),
        base_url: "https://api.deepseek.com/v1".into(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("earlier question"),
            hrdr_agent::Message::assistant("earlier answer"),
        ],
        transcript: vec![Entry::user("earlier question")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(131_072),
            ..Default::default()
        },
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&saved, true).unwrap().unwrap();
    let saved_id = outcome.id.clone();
    // Release the save's open-lock so the startup auto-resume can take ownership.
    drop(outcome);

    let mut config = AgentConfig {
        cwd,
        model: "agy://gemini-4-neon-high".parse().unwrap(),
        context_window: Some(524_288),
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    config.providers.insert(
        "agy".to_string(),
        hrdr_agent::ProviderConfig {
            kind: Some(hrdr_agent::ProviderProtocol::Acp),
            command: Some("nonexistent-fake-agy-binary".to_string()),
            args: vec!["acp".to_string()],
            ..Default::default()
        },
    );
    let ui = hrdr_app::UiConfig {
        auto_resume: true,
        ..Default::default()
    };
    let mut app = App::new_with_options(config, ui, TEST_LOGO, true, true, test_clipboard).unwrap();
    let mut rx = app.rx.take().expect("fresh app has its receiver");

    assert!(
        app.pending_auto_resume,
        "deferred startup must keep auto_resume pending until spawn_auto_resume"
    );
    assert!(!app.auto_resume_in_flight);
    assert!(
        app.state().id.is_none(),
        "deferred startup must not resume synchronously during App::new_with_options"
    );
    assert!(app.state().messages.is_empty());

    app.spawn_auto_resume();
    assert!(!app.pending_auto_resume);
    assert!(app.auto_resume_in_flight);
    assert!(app.spinner_live());

    let mut term = Terminal::new(TestBackend::new(90, 30)).unwrap();
    term.draw(|f| ui::draw(f, &mut app)).unwrap();
    let screen = buffer_to_string(term.backend().buffer());
    assert!(
        screen.contains("resuming session…") || screen.contains("resuming session~"),
        "in-flight async auto_resume should display the resuming indicator:\n{screen}"
    );

    let loaded_msg = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let msg = rx.recv().await.expect("turn channel closed");
            match msg {
                msg @ TurnMsg::AutoResumeLoaded { .. } => return msg,
                other => app.on_turn_msg(other),
            }
        }
    })
    .await
    .expect("timed out waiting for AutoResumeLoaded");

    app.on_turn_msg(loaded_msg);
    app.sync_panes();

    assert!(!app.auto_resume_in_flight);
    assert_eq!(app.state().id.as_deref(), Some(saved_id.as_str()));
    assert!(
        app.active_lock.is_some(),
        "adopted async resume must hold the session open-lock"
    );
    assert_eq!(
        app.state().model.to_string(),
        "agy://gemini-4-neon-high",
        "explicit --model must be preserved across async auto_resume"
    );
    assert_eq!(app.state().usage.context_window, Some(524_288));
    assert_eq!(app.state().messages.len(), 3);
    assert!(
        app.state()
            .messages
            .iter()
            .any(|m| m.content.as_deref() == Some("earlier question")),
        "resumed session messages should be restored"
    );
    assert!(
        app.state()
            .messages
            .iter()
            .any(|m| m.content.as_deref() == Some("earlier answer")),
        "resumed session messages should include earlier assistant reply"
    );
    let path = hrdr_app::session_file_path(&cwd_str, &saved_id);
    assert!(
        matches!(
            hrdr_app::Session::open_path(&path, true),
            Err(hrdr_app::OpenError::Busy { .. })
        ),
        "resumed session file must remain locked by the active app"
    );
}

/// If the user starts a new session (`/new` / `clear_all`) or submits a prompt
/// before `TurnMsg::AutoResumeLoaded` arrives, the late resume is discarded
/// without clobbering the new session, and its `SessionLock` is released so
/// the session file can be locked again.
#[tokio::test]
async fn async_auto_resume_is_discarded_after_new_session_or_submit() {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![MockReply::Text("fresh reply".into())]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let cwd_str = cwd.display().to_string();

    let saved = hrdr_app::SessionState {
        name: "Old Session".into(),
        cwd: cwd_str.clone(),
        model: "local://test-model".parse().unwrap(),
        base_url: mock.base_url.clone(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("stale prompt"),
            hrdr_agent::Message::assistant("stale answer"),
        ],
        transcript: vec![Entry::user("stale prompt")],
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&saved, true).unwrap().unwrap();
    let saved_id = outcome.id.clone();
    drop(outcome);
    let path = hrdr_app::session_file_path(&cwd_str, &saved_id);

    let config = AgentConfig {
        base_url: mock.base_url.clone(),
        model: "local://test-model".parse().unwrap(),
        cwd,
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: true,
        ..Default::default()
    };
    let mut app =
        App::new_with_options(config, ui, TEST_LOGO, false, true, test_clipboard).unwrap();
    let mut rx = app.rx.take().expect("fresh app has its receiver");

    // 1. `/new` (`clear_all`) before the in-flight resume arrives.
    app.spawn_auto_resume();
    let (generation, loaded) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let msg = rx.recv().await.expect("turn channel closed");
            match msg {
                TurnMsg::AutoResumeLoaded { generation, loaded } => return (generation, loaded),
                other => app.on_turn_msg(other),
            }
        }
    })
    .await
    .expect("timed out waiting for AutoResumeLoaded");
    assert!(
        loaded.is_some(),
        "background auto_resume should have found and locked the saved session"
    );
    assert!(
        matches!(
            hrdr_app::Session::open_path(&path, true),
            Err(hrdr_app::OpenError::Busy { .. })
        ),
        "in-flight loaded payload holds the session lock before delivery"
    );

    app.clear_all();
    assert!(!app.auto_resume_in_flight);
    app.on_turn_msg(TurnMsg::AutoResumeLoaded { generation, loaded });
    assert!(
        app.state().id.is_none(),
        "stale AutoResumeLoaded after /new must not adopt the old session"
    );
    assert!(app.state().messages.is_empty());
    assert!(app.active_lock.is_none());
    let (_, lock) = hrdr_app::Session::open_path(&path, true)
        .expect("discarding stale AutoResumeLoaded must release its SessionLock");
    drop(lock);

    // 2. Submitting a user prompt before the in-flight resume arrives.
    app.pending_auto_resume = true;
    app.spawn_auto_resume();
    let (gen2, loaded2) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let msg = rx.recv().await.expect("turn channel closed");
            match msg {
                TurnMsg::AutoResumeLoaded { generation, loaded } => return (generation, loaded),
                other => app.on_turn_msg(other),
            }
        }
    })
    .await
    .expect("timed out waiting for second AutoResumeLoaded");
    assert!(loaded2.is_some());

    app.submit_input("brand new prompt".to_string());
    assert!(!app.auto_resume_in_flight);
    app.on_turn_msg(TurnMsg::AutoResumeLoaded {
        generation: gen2,
        loaded: loaded2,
    });
    assert_ne!(
        app.state().id.as_deref(),
        Some(saved_id.as_str()),
        "stale AutoResumeLoaded after prompt submit must not overwrite the new session"
    );
    let (_, lock2) = hrdr_app::Session::open_path(&path, true)
        .expect("discarding stale AutoResumeLoaded after submit must release its SessionLock");
    drop(lock2);
    // Clean up the spawned turn before exiting the test.
    if app.running() {
        app.cancel_turn();
    }
}

/// Tail-first async `auto_resume` renders the newest turns immediately on
/// `TurnMsg::AutoResumeLoaded`, then backfills the skipped older prefix via
/// `TurnMsg::TranscriptBackfill` without shifting `scroll_offset` or jumping
/// the viewport; a stale backfill arriving after `/new` is discarded.
#[tokio::test]
async fn tail_first_async_auto_resume_renders_latest_turns_then_backfills_older_history_without_scroll_jump()
 {
    let _data_home = isolated_data_home();
    let mock = MockServer::start(vec![]).await;
    let cwd_dir = tempfile::tempdir().unwrap();
    let cwd = cwd_dir.path().to_path_buf();
    let cwd_str = cwd.display().to_string();

    let total_turns = hrdr_app::DEFAULT_TAIL_RESUME_TURNS + 4;
    let mut messages = vec![hrdr_agent::Message::system("sys")];
    for turn in 0..total_turns {
        messages.push(hrdr_agent::Message::user(format!("prompt turn {turn:02}")));
        messages.push(hrdr_agent::Message::assistant(format!(
            "reply turn {turn:02}\nline two of turn {turn:02}\nline three of turn {turn:02}"
        )));
    }
    let saved = hrdr_app::SessionState {
        name: "Long History".into(),
        cwd: cwd_str.clone(),
        model: "local://test-model".parse().unwrap(),
        base_url: mock.base_url.clone(),
        messages,
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&saved, true).unwrap().unwrap();
    let saved_id = outcome.id.clone();
    drop(outcome);

    // Write the sibling `<id>.jsonl` with `total_turns` main-shaped
    // Steered/Text turns.
    let jsonl_path = hrdr_app::session_transcript_path(&cwd_str, &saved_id);
    let mut jsonl = String::new();
    for turn in 0..total_turns {
        let steered = serde_json::json!({
            "t": "steered",
            "text": format!("prompt turn {turn:02}"),
        });
        let text = serde_json::json!({
            "t": "text",
            "chunk": format!("reply turn {turn:02}\nline two of turn {turn:02}\nline three of turn {turn:02}"),
        });
        jsonl.push_str(&steered.to_string());
        jsonl.push('\n');
        jsonl.push_str(&text.to_string());
        jsonl.push('\n');
    }
    std::fs::write(&jsonl_path, jsonl).unwrap();

    let config = AgentConfig {
        base_url: mock.base_url.clone(),
        model: "local://test-model".parse().unwrap(),
        cwd,
        sandbox: hrdr_tools::SandboxMode::None,
        ..Default::default()
    };
    let ui = hrdr_app::UiConfig {
        auto_resume: true,
        ..Default::default()
    };
    let mut app =
        App::new_with_options(config, ui, TEST_LOGO, false, true, test_clipboard).unwrap();
    let mut rx = app.rx.take().expect("fresh app has its receiver");

    app.spawn_auto_resume();
    let loaded_msg = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let msg = rx.recv().await.expect("turn channel closed");
            match msg {
                msg @ TurnMsg::AutoResumeLoaded { .. } => return msg,
                other => app.on_turn_msg(other),
            }
        }
    })
    .await
    .expect("timed out waiting for AutoResumeLoaded");

    app.on_turn_msg(loaded_msg);
    app.sync_panes();

    // Tail-first phase: only the newest `DEFAULT_TAIL_RESUME_TURNS` turns are
    // present immediately (turns 4..12), while turns 0..4 have not been
    // backfilled yet.
    let initial_users: Vec<String> = app
        .transcript()
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::User(s) => Some(s.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        initial_users.len(),
        hrdr_app::DEFAULT_TAIL_RESUME_TURNS,
        "initial tail-first resume should load only the newest turns: {initial_users:?}"
    );
    assert_eq!(initial_users[0], "prompt turn 04");
    assert_eq!(
        initial_users.last().map(String::as_str),
        Some("prompt turn 11")
    );

    // Render and scroll up 4 rows from the bottom so we can verify viewport
    // preservation across the backfill.
    let mut term = Terminal::new(TestBackend::new(90, 24)).unwrap();
    term.draw(|f| ui::draw(f, &mut app)).unwrap();
    assert!(
        app.max_scroll >= 4,
        "expected scrollable tail viewport, got max_scroll={}",
        app.max_scroll
    );
    app.scroll_offset = 4;
    term.draw(|f| ui::draw(f, &mut app)).unwrap();
    let before_max_scroll = app.max_scroll;
    let before_rows: Vec<String> = {
        let buf = term.backend().buffer();
        let rect = app.transcript_rect;
        (rect.y..rect.y + rect.h)
            .map(|y| {
                (rect.x..rect.x + rect.w)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    };

    // Bumping `auto_resume_generation` after adoption (e.g. submitting a
    // follow-up prompt or running `/cwd`) must NOT drop an in-flight prefix
    // backfill for the already-adopted session.
    app.cancel_pending_auto_resume();

    // Receive and apply the background prefix backfill.
    let backfill_msg = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let msg = rx.recv().await.expect("turn channel closed");
            match msg {
                msg @ TurnMsg::TranscriptBackfill { .. } => return msg,
                other => app.on_turn_msg(other),
            }
        }
    })
    .await
    .expect("timed out waiting for TranscriptBackfill");
    let backfill_generation = match &backfill_msg {
        TurnMsg::TranscriptBackfill { generation, .. } => *generation,
        _ => unreachable!(),
    };

    let rev_before = app.transcript_view_revision;
    app.on_turn_msg(backfill_msg);
    app.sync_panes();
    assert!(
        app.transcript_view_revision > rev_before,
        "TranscriptBackfill must bump transcript_view_revision"
    );

    let all_users: Vec<String> = app
        .transcript()
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::User(s) => Some(s.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(all_users.len(), total_turns);
    assert_eq!(all_users[0], "prompt turn 00");
    assert_eq!(all_users[4], "prompt turn 04");
    assert_eq!(all_users[total_turns - 1], "prompt turn 11");

    // Re-render and verify zero viewport jump: scroll_offset stays 4,
    // max_scroll grew for the prepended history, and the visible transcript
    // rows are identical.
    term.draw(|f| ui::draw(f, &mut app)).unwrap();
    assert_eq!(
        app.scroll_offset, 4,
        "backfill must preserve scroll_offset without jumping"
    );
    assert!(
        app.max_scroll > before_max_scroll,
        "backfill must increase max_scroll (before={before_max_scroll}, after={})",
        app.max_scroll
    );
    let after_rows: Vec<String> = {
        let buf = term.backend().buffer();
        let rect = app.transcript_rect;
        (rect.y..rect.y + rect.h)
            .map(|y| {
                (rect.x..rect.x + rect.w)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    };
    assert_eq!(
        after_rows, before_rows,
        "visible transcript rows must not shift when older history is backfilled"
    );

    // Stale backfill arriving after `/new` (`clear_all`) must be discarded.
    app.clear_all();
    let fresh_len = app.transcript().len();
    app.on_turn_msg(TurnMsg::TranscriptBackfill {
        generation: backfill_generation,
        session_id: saved_id,
        older_entries: vec![Entry::user("stale older turn")],
    });
    assert_eq!(
        app.transcript().len(),
        fresh_len,
        "stale TranscriptBackfill after /new must be discarded"
    );
    assert!(
        !app.transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(s) if s == "stale older turn"))
    );
}

/// An `[error] ` entry embedded in an older session file draws as an error —
/// the marker picks the error colour and the bar, and the marker itself is
/// not drawn — exactly like an error the live turn produced. The entry comes
/// from that file's own transcript (there is no event log here), not from a
/// replay.
#[tokio::test]
async fn a_resumed_session_draws_an_old_error_entry_as_an_error() {
    let mut h = Harness::with_offline_zen(vec![]).await;
    let saved = hrdr_app::SessionState {
        cwd: h.app.current_cwd(),
        model: "zen://kimi-k2".parse().unwrap(),
        base_url: "https://saved.example/v1".into(),
        messages: vec![hrdr_agent::Message::system("sys")],
        transcript: vec![
            Entry::user("earlier"),
            Entry::system("[error] turn failed: boom"),
        ],
        ..Default::default()
    };
    h.app
        .apply_session("old".to_string(), hrdr_app::Session::new(saved));
    h.settle_switch().await;
    h.app.sync_panes();
    assert!(
        h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::System(t) if t.contains("turn failed: boom"))),
        "the old error entry came back with the session"
    );
    // A resume toast would cover the top rows; drop it before drawing.
    h.app.toasts = hjkl_holler::HollerBus::new();

    // Nord, where the readable error text differs from the mark's error
    // colour — Tokyo Night's two are the same colour, so the assertion below
    // would pass either way. Set before the first frame: the render caches
    // hold the rows a frame draws.
    h.app.theme = crate::theme::Theme::load(Some("nord"), hrdr_app::ColorDepth::TrueColor);
    let screen = h.render();
    assert!(
        screen.contains("turn failed: boom"),
        "the message is missing:\n{screen}"
    );
    assert!(
        !screen.contains("[error]"),
        "the marker is still drawn:\n{screen}"
    );

    let buf = h.frame();
    let y = (0..buf.area.height)
        .find(|&y| {
            (0..buf.area.width)
                .filter_map(|x| buf.cell(Position::new(x, y)).map(|c| c.symbol()))
                .collect::<String>()
                .contains("turn failed: boom")
        })
        .unwrap_or_else(|| panic!("no row with the message:\n{screen}"));
    let bar = buf.cell(Position::new(0, y)).expect("the bar cell");
    assert_eq!(
        bar.symbol(),
        crate::ui::BORDER_BAR,
        "the error bar is drawn"
    );
    assert_eq!(bar.fg, h.app.theme.error, "the bar wears the error colour");
    let first = buf
        .cell(Position::new(2, y))
        .expect("the first content cell");
    assert_eq!(
        first.fg, h.app.theme.error_text,
        "the message is drawn in the readable error colour"
    );
}
