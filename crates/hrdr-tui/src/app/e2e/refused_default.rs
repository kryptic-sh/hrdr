//! A refused startup default: the picker it opens and the launch line held
//! behind it.

use super::*;

/// A harness launched on `local://refused-model`, plus the recovery `main` would
/// hand the TUI for it — no frontend call made yet, so a test can drive the
/// production wiring itself.
async fn refused_startup_harness() -> (Harness, crate::RefusedDefault) {
    let h = Harness::build_with(
        vec![MockReply::Text("on it".to_string())],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |config| {
            // The launch settled on an identity this endpoint does not serve — the
            // situation a refusal reports.
            config.model = "local://refused-model".parse().unwrap();
            // …and `local` is defined as a provider TABLE pointing at the mock: a
            // `/model` switch re-resolves the endpoint from the provider, so this is
            // what lets the test watch the picked model actually land and answer.
            config.providers.insert(
                "local".to_string(),
                hrdr_agent::ProviderConfig {
                    base_url: config.base_url.clone(),
                    model: Some("test-model".to_string()),
                    ..Default::default()
                },
            );
        },
    )
    .await;
    let denied = hrdr_agent::NotEntitled {
        provider: "local".to_string(),
        model: "refused-model".to_string(),
        entitled: vec!["test-model".to_string()],
        fallback: None,
    };
    let Some(hrdr_app::Recovery::Ask { refused, notice }) =
        hrdr_app::recover_refused(&denied, true, false)
    else {
        panic!("an interactive refusal is a question");
    };
    assert_eq!(refused.to_string(), "local://refused-model");
    (h, crate::RefusedDefault { refused, notice })
}

/// A launch that settles on a refused identity, up to the seam `main` hands the
/// TUI: the same [`hrdr_app::recover_refused`] call decides the notice and the
/// identity, and `apply_refused_default` is what `hrdr_tui::run` calls with it.
///
/// Returns the harness (launched on `local://refused-model`) and the notice now in
/// its transcript.
async fn refused_startup_picker() -> (Harness, String) {
    let (mut h, refused) = refused_startup_harness().await;
    let notice = refused.notice.clone();
    crate::apply_refused_default(&mut h.app, Some(refused));
    assert!(
        h.app.model_selector.is_some(),
        "the picker is open so the user can choose"
    );
    (h, notice)
}

/// A refused startup default still starts the TUI: the transcript says why — in a
/// persistent line, not a toast — and the model picker opens on the refused
/// identity's provider. Nothing is substituted: the session stays where it was
/// and the config is untouched until the user answers.
#[tokio::test]
async fn a_refused_startup_default_shows_the_reason_and_opens_the_picker() {
    let (mut h, notice) = refused_startup_picker().await;

    assert!(
        h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Notice(s) if s == &notice)),
        "the reason is a persistent startup line, not a transient toast:\n{:?}",
        h.app.transcript()
    );
    assert!(
        notice.contains("local://refused-model"),
        "the identity that failed is named: {notice}"
    );
    let selector = h
        .app
        .model_selector
        .as_ref()
        .expect("the picker opens so the user can choose");
    assert!(selector.rows().count() > 0, "the picker is not empty");
    assert!(
        selector.rows().all(|c| c.provider == "local"),
        "restricted to the refused provider's usable models: {:?}",
        selector.rows().collect::<Vec<_>>()
    );
    assert!(
        h.render().contains("Search"),
        "the picker is on screen: {}",
        h.render()
    );

    // The refusal is a question, not a switch: the session is still on the
    // identity it launched on, and no choice was written to the config.
    assert_eq!(h.app.state().model.to_string(), "local://refused-model");
    assert_eq!(h.app.cfg.model.to_string(), "local://refused-model");
    assert_eq!(h._mock.request_count(), 0, "nothing was sent");
}

/// The model-mismatch guard: a refusal names the model LAUNCH settled on, and a
/// session running a different model must act on none of it. The harness does not
/// auto-resume (`auto_resume: false`), so this covers exactly that guard — not a
/// resumed session replacing the identity.
#[tokio::test]
async fn a_refusal_of_another_model_than_the_session_runs_is_silent() {
    let mut h = Harness::new(vec![]).await;
    assert_eq!(
        h.app.state().model.to_string(),
        "local://test-model",
        "the premise: the session runs a different model from the refusal's (no resume here)"
    );
    let denied = hrdr_agent::NotEntitled {
        provider: "local".to_string(),
        model: "refused-model".to_string(),
        entitled: vec!["test-model".to_string()],
        fallback: None,
    };
    let Some(hrdr_app::Recovery::Ask { refused, notice }) =
        hrdr_app::recover_refused(&denied, true, false)
    else {
        panic!("an interactive refusal is a question");
    };
    h.app.recover_refused_default(crate::RefusedDefault {
        refused,
        notice: notice.clone(),
    });

    assert!(
        h.app.model_selector.is_none(),
        "no picker for a model the session is not on"
    );
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Notice(s) if s == &notice)),
        "and nothing is said about it either"
    );
}

/// The bug this item exists for: `hrdr "fix the bug"` used to submit the message
/// before the first frame, so the turn went out on the identity the account had
/// just refused — while the picker meant to replace it was on screen. The line
/// waits for the pick.
#[tokio::test]
async fn a_launch_message_is_not_sent_while_the_refused_default_picker_is_open() {
    let (mut h, _) = refused_startup_picker().await;

    assert!(matches!(
        h.app.submit_startup_input("fix the bug".to_string()),
        Action::None
    ));
    h.pump().await;

    assert!(!h.app.running(), "no turn starts while the picker is open");
    assert_eq!(h._mock.request_count(), 0, "nothing reached the model");
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t.contains("fix the bug"))),
        "the message is not in the conversation: {:?}",
        h.app.transcript()
    );
    assert!(
        h.app.model_selector.is_some(),
        "the picker still owns the screen"
    );
}

/// A launch COMMAND is not a prompt: `/new`, `!cmd` still do their work
/// immediately, picker or not — only a message waits for a model to send it to.
#[tokio::test]
async fn a_launch_command_still_runs_while_the_refused_default_picker_is_open() {
    let (mut h, _) = refused_startup_picker().await;

    // `/help` takes the local slash path: it prints its popup now.
    assert!(matches!(
        h.app.submit_startup_input("/help".to_string()),
        Action::None
    ));
    assert!(
        h.app.held_startup_input.is_none(),
        "a command is not held for a model pick"
    );
    let printed = h
        .app
        .popup
        .as_ref()
        .map(|p| p.text.clone())
        .expect("the /help popup: the command ran");
    assert!(printed.contains("/model"), "{printed}");
    assert!(!h.app.running(), "a slash command starts no turn");

    // `!cmd` takes the local shell-escape path: the shell starts now, and no
    // model turn is spawned for it.
    if !no_user_shell() {
        assert!(matches!(
            h.app.submit_startup_input("!echo launch-shell".to_string()),
            Action::None
        ));
        assert!(
            h.app.held_startup_input.is_none(),
            "a shell escape is not held for a model pick"
        );
        assert!(
            h.app.user_shell.is_some(),
            "the !cmd path started the user's shell"
        );
        assert_eq!(h._mock.request_count(), 0, "and no model turn was started");
    }
}

/// …and it is sent once the pick has landed — not on the keystroke, and not
/// before the switch is applied.
#[tokio::test]
async fn a_launch_message_is_sent_once_the_model_pick_lands() {
    let (mut h, _) = refused_startup_picker().await;
    h.app.submit_startup_input("fix the bug".to_string());

    let picked = {
        let selector = h.app.model_selector.as_ref().expect("the picker is open");
        match selector.current() {
            Some(choice) => choice.clone(),
            None => panic!("the picker has a row to pick"),
        }
    };
    assert_ne!(
        format!("{}://{}", picked.provider, picked.model),
        "local://refused-model",
        "the pick is a different identity from the one refused"
    );

    h.press(KeyCode::Enter);
    h.wait_for("the model switch", |msg| {
        matches!(msg, TurnMsg::SwitchComplete(..))
    })
    .await;
    h.pump().await;

    let screen = h.render();
    assert!(
        screen.contains("fix the bug"),
        "the held message went out after the pick: {screen}"
    );
    assert!(
        screen.contains("on it"),
        "and the model answered it: {screen}"
    );
    assert_eq!(
        h.app.state().model.to_string(),
        format!("{}://{}", picked.provider, picked.model),
        "on the model the user picked"
    );
    assert_eq!(
        h.app.cfg.model.to_string(),
        "local://refused-model",
        "and the config is untouched — Enter is a switch for this session only"
    );
}

/// A `:name` prompt command is a MESSAGE, not a local command: `:review` expands
/// into a normal prompt (in `hrdr_app::prepare_outgoing_tracked`), so with the
/// refused-default picker open it waits for the pick like any other launch
/// message — and is never sent on the identity the account just refused.
#[tokio::test]
async fn a_launch_prompt_command_is_held_like_any_other_message() {
    let (mut h, _) = refused_startup_picker().await;

    assert!(matches!(
        h.app.submit_startup_input(":review src/lib.rs".to_string()),
        Action::None
    ));
    h.pump().await;

    assert_eq!(
        h.app.held_startup_input.as_deref(),
        Some(":review src/lib.rs"),
        "the prompt command is held, not run"
    );
    assert!(!h.app.running(), "no turn starts while the picker is open");
    assert_eq!(h._mock.request_count(), 0, "nothing reached the model");
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t.contains(":review"))),
        "the line is not in the conversation: {:?}",
        h.app.transcript()
    );

    // The switch releases it: only now does it become the model turn it always was.
    h.press(KeyCode::Enter);
    h.wait_for("the model switch", |msg| {
        matches!(msg, TurnMsg::SwitchComplete(..))
    })
    .await;
    h.pump().await;

    assert!(
        h.app.held_startup_input.is_none(),
        "the pick released the held line"
    );
    let screen = h.render();
    assert!(
        screen.contains(":review src/lib.rs"),
        "the held line went out after the pick: {screen}"
    );
    assert!(
        screen.contains("on it"),
        "and the model answered it: {screen}"
    );
    assert!(
        h._mock.request_count() > 0,
        "the turn ran on the picked identity"
    );
}

/// A path-like `/` line is not an attempted slash command (`/etc/hosts` is not a
/// command name), so it becomes a model turn — and therefore waits behind the
/// refused-default picker instead of being sent on the refused identity.
#[tokio::test]
async fn a_launch_path_like_slash_line_is_held() {
    let (mut h, _) = refused_startup_picker().await;

    assert!(matches!(
        h.app
            .submit_startup_input("/etc/hosts looks wrong".to_string()),
        Action::None
    ));
    h.pump().await;

    assert_eq!(
        h.app.held_startup_input.as_deref(),
        Some("/etc/hosts looks wrong"),
        "the message is held, not routed as a command"
    );
    assert!(!h.app.running(), "no turn starts while the picker is open");
    assert_eq!(h._mock.request_count(), 0, "nothing reached the model");
    assert!(
        !h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(t) if t.contains("/etc/hosts"))),
        "the line is not in the conversation: {:?}",
        h.app.transcript()
    );

    // The switch releases it: only now does it become a model turn.
    h.press(KeyCode::Enter);
    h.wait_for("the model switch", |msg| {
        matches!(msg, TurnMsg::SwitchComplete(..))
    })
    .await;
    h.pump().await;

    assert!(
        h.app.held_startup_input.is_none(),
        "the pick released the held line"
    );
    let screen = h.render();
    assert!(
        screen.contains("/etc/hosts looks wrong"),
        "the held line went out after the pick: {screen}"
    );
    assert!(
        screen.contains("on it"),
        "and the model answered it: {screen}"
    );
    assert!(
        h._mock.request_count() > 0,
        "the turn ran on the picked identity"
    );
}

/// A launch draft holding two messages keeps both: the local command written
/// between them runs now, and neither message replaces the other while the
/// pick is open.
#[tokio::test]
async fn a_launch_draft_holds_every_message_item_for_the_pick() {
    let (mut h, _) = refused_startup_picker().await;

    assert!(matches!(
        h.app
            .submit_startup_input("first line\n/help\nsecond line".to_string()),
        Action::None
    ));
    h.pump().await;

    assert_eq!(
        h.app.held_startup_input.as_deref(),
        Some("first line\nsecond line"),
        "every message item of the draft is held, in order"
    );
    assert!(h.app.popup.is_some(), "the command between them ran now");
    assert!(!h.app.running(), "no turn starts while the picker is open");
    assert_eq!(h._mock.request_count(), 0, "nothing reached the model");
}

/// The production wiring `main` → TUI: `apply_refused_default` with a recovery
/// shows the reason and opens the picker; `None` (an ordinary launch) changes
/// nothing.
#[tokio::test]
async fn apply_refused_default_answers_only_a_refusal() {
    let (mut h, refused) = refused_startup_harness().await;
    crate::apply_refused_default(&mut h.app, Some(refused.clone()));

    assert!(
        h.app.model_selector.is_some(),
        "the picker opens on the refused provider"
    );
    assert!(
        h.app
            .transcript()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::Notice(s) if s == &refused.notice)),
        "the reason is a persistent startup line: {:?}",
        h.app.transcript()
    );

    let mut h = Harness::new(vec![]).await;
    let before = h.app.transcript().len();
    crate::apply_refused_default(&mut h.app, None);
    assert!(h.app.model_selector.is_none(), "no picker for `None`");
    assert_eq!(
        h.app.transcript().len(),
        before,
        "and nothing is said for `None`"
    );
}

/// The production wiring `run_loop` uses: the launch line goes through
/// `submit_startup_input`, so a message waits behind the refused-default picker
/// while a local command still runs immediately.
#[tokio::test]
async fn dispatch_launch_command_routes_through_the_startup_hold() {
    let (mut h, _) = refused_startup_picker().await;

    assert!(matches!(
        crate::tui::dispatch_launch_command(&mut h.app, Some("hello".to_string())),
        Action::None
    ));
    assert_eq!(
        h.app.held_startup_input.as_deref(),
        Some("hello"),
        "a message is held behind the picker"
    );
    assert!(
        !h.app.running(),
        "and no turn starts on the refused identity"
    );

    assert!(matches!(
        crate::tui::dispatch_launch_command(&mut h.app, Some("/help".to_string())),
        Action::None
    ));
    assert!(
        h.app.popup.is_some(),
        "`/help` still runs immediately, picker or not"
    );
}

/// Restoring a held launch line must not wipe what the user has typed since: the
/// held line goes ABOVE it, as one undoable edit.
#[tokio::test]
async fn restoring_a_held_line_keeps_what_the_user_typed() {
    let mut h = Harness::new(vec![]).await;
    h.app.held_startup_input = Some("fix the bug".to_string());
    h.app.editor.set_content("second thoughts");

    h.app.restore_held_startup_input();

    assert_eq!(
        h.app.editor.content(),
        "fix the bug\nsecond thoughts",
        "the held line sits above the text the user typed"
    );
    assert!(h.app.held_startup_input.is_none());

    // An empty composer still just takes the held line (no stray blank line).
    h.app.held_startup_input = Some("fix the bug".to_string());
    h.app.editor.set_content("");
    h.app.restore_held_startup_input();
    assert_eq!(h.app.editor.content(), "fix the bug");
}

/// A full event queue must DELAY `SwitchComplete`, never drop it: it is the only
/// thing that releases a held launch message, so a lost completion strands the
/// user's words behind a switch that already landed.
#[tokio::test]
async fn a_full_event_queue_delays_the_switch_completion_instead_of_losing_it() {
    use hrdr_app::CommandHost;

    let mut h = Harness::new(vec![]).await;
    let poster = {
        super::super::commands::TuiHost {
            app: &mut h.app,
            from_hub: false,
            hub_error: None,
        }
        .switch_completion_poster(hrdr_app::PaneId::MAIN)
    };

    // Fill the queue to capacity: the fast path cannot take the completion now.
    for _ in 0..super::super::TUI_EVENT_CAP {
        h.app
            .tx
            .try_send(TurnMsg::PeerReady)
            .expect("room while filling the queue");
    }
    poster(hrdr_app::SwitchCompletion::default());
    drop(poster);

    // The fallback task sends as soon as there is room, so draining reveals it.
    let mut delivered = false;
    for _ in 0..=super::super::TUI_EVENT_CAP {
        let msg = h.rx.recv().await.expect("the queue stays open");
        if matches!(msg, TurnMsg::SwitchComplete(..)) {
            delivered = true;
            break;
        }
    }
    assert!(
        delivered,
        "the completion was delivered once the queue drained, not dropped"
    );
}

/// Cancelling the picker never drops the user's words and never sends them: they
/// go back into the input box, where the next Enter is the user's own decision.
#[tokio::test]
async fn a_launch_message_returns_to_the_composer_when_the_picker_is_cancelled() {
    let (mut h, _) = refused_startup_picker().await;
    h.app.submit_startup_input("fix the bug".to_string());

    h.press(KeyCode::Esc);

    assert!(h.app.model_selector.is_none(), "Esc closes the picker");
    assert_eq!(
        h.app.editor.content(),
        "fix the bug",
        "the message is back in the composer"
    );
    assert!(!h.app.running());
    assert_eq!(h._mock.request_count(), 0, "and was never sent");
}

/// A pick that cannot be applied starts no switch, so nothing will ever release a
/// held launch message — it goes back to the composer, never out on the identity
/// that was refused.
#[tokio::test]
async fn a_launch_message_returns_to_the_composer_when_the_pick_cannot_be_applied() {
    let (mut h, _) = refused_startup_picker().await;
    // Stand in for a picker row that does not resolve — `apply_choice` rejects the
    // provider before any switch task (and its completion) exists.
    h.app.model_selector = Some(crate::app::model_selector(vec![hrdr_agent::ModelChoice {
        provider: "no-such-provider".into(),
        model: "m".into(),
        provider_label: "No Such Provider".into(),
        model_label: "m".into(),
        context_window: None,
    }]));
    h.app.submit_startup_input("fix the bug".to_string());

    h.press(KeyCode::Enter);
    h.pump().await;

    assert_eq!(
        h.app.editor.content(),
        "fix the bug",
        "the message waits in the composer, unsent"
    );
    assert!(!h.app.running(), "and no turn started");
    assert_eq!(h._mock.request_count(), 0);
}
