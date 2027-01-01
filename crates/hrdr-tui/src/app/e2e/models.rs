//! Model, session, theme and effort pickers, login and the model catalog.

use super::*;

/// The `/login` modal drives the whole flow: a provider picker first (same
/// chrome as the other pickers), then a masked key field for a key-based
/// provider. The raw key never renders and never touches the input editor,
/// and Esc cancels without saving.
#[tokio::test]
async fn login_modal_flow_masks_the_key_entry() {
    let mut h = Harness::new(vec![]).await;
    h.submit("/login").await;
    assert!(
        matches!(
            h.app.login_modal,
            Some(crate::app::LoginModal::Providers(_))
        ),
        "/login opens the provider picker"
    );
    let screen = h.render();
    assert!(screen.contains("OpenAI"), "providers listed:\n{screen}");
    assert!(screen.contains("OAuth"), "auth-method column:\n{screen}");

    // Narrow to OpenAI (remote, key-based) and continue → the key phase.
    h.type_str("openai");
    h.press(KeyCode::Enter);
    assert!(
        matches!(h.app.login_modal, Some(crate::app::LoginModal::Key { .. })),
        "a key-based provider advances to the key field"
    );
    let screen = h.render();
    assert!(
        screen.contains("PLAINTEXT"),
        "the storage warning shows:\n{screen}"
    );

    h.type_str("sk-super-secret-value");
    let screen = h.render();
    assert!(
        !screen.contains("sk-super-secret"),
        "the raw key must never render:\n{screen}"
    );
    assert!(
        screen.contains('•'),
        "masked bullets render in its place:\n{screen}"
    );
    assert!(
        h.app.editor.content().is_empty(),
        "the key bypasses the input editor entirely"
    );

    // Esc cancels without saving anything.
    h.press(KeyCode::Esc);
    assert!(h.app.login_modal.is_none(), "Esc closes the modal");
}

/// A browser login's late result is applied only when its `login_id` matches the
/// current `Authorizing` pending state — a stale/duplicate login is ignored.
#[tokio::test]
async fn browser_login_ignores_a_stale_login_id() {
    let mut h = Harness::new(vec![]).await;
    h.app.login_modal = Some(crate::app::LoginModal::Authorizing {
        login_id: 2,
        provider: "openai".to_string(),
        label: "ChatGPT".to_string(),
    });
    // A late result from an older login (id 1) must not disturb id 2.
    h.app.on_browser_login(hrdr_app::BrowserLoginOutcome {
        login_id: 1,
        provider: "openai".to_string(),
        token_saved: true,
        error: None,
    });
    assert!(
        matches!(
            h.app.login_modal,
            Some(crate::app::LoginModal::Authorizing { login_id: 2, .. })
        ),
        "a stale login result must leave the current pending login intact"
    );
}

/// Esc abandons an in-flight browser login; a later result for it is then
/// dropped (no matching `Authorizing`).
#[tokio::test]
async fn browser_login_esc_cancels_then_late_result_is_dropped() {
    let mut h = Harness::new(vec![]).await;
    h.app.login_modal = Some(crate::app::LoginModal::Authorizing {
        login_id: 1,
        provider: "openai".to_string(),
        label: "ChatGPT".to_string(),
    });
    // A long-lived task stands in for the real callback/exchange future.
    let handle = tokio::spawn(async {
        std::future::pending::<()>().await;
    });
    h.app.browser_login_task = Some(handle);
    h.press(KeyCode::Esc);
    assert!(
        h.app.login_modal.is_none(),
        "Esc abandons the pending login"
    );
    assert!(
        h.app.browser_login_task.is_none(),
        "Esc aborts + drops the in-flight login task (freeing the callback port)"
    );
    // The in-flight task's late result now matches nothing → no-op.
    h.app.on_browser_login(hrdr_app::BrowserLoginOutcome {
        login_id: 1,
        provider: "openai".to_string(),
        token_saved: true,
        error: None,
    });
    assert!(
        h.app.login_modal.is_none(),
        "a cancelled login's late result does nothing"
    );
}

/// A matching, successful ChatGPT browser login runs the switch transaction: the
/// modal closes, a usable default model is seeded, and the model picker opens so
/// the user can switch to another entitled model.
///
/// The login targets the merged built-in `openai` (the OAuth credential lives in
/// the `openai` slot), which declares no default model — so the login slice seeds
/// the ChatGPT subscription default (`gpt-5.5`) as the model last used on `openai`.
/// The switch then lands on a talkable model instead of stalling on `NeedsModel`,
/// and the picker still opens for a deliberate choice.
#[tokio::test]
async fn browser_login_success_seeds_default_and_opens_the_model_picker() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.app.login_modal = Some(crate::app::LoginModal::Authorizing {
        login_id: 7,
        provider: "openai".to_string(),
        label: "ChatGPT subscription".to_string(),
    });
    h.app.on_browser_login(hrdr_app::BrowserLoginOutcome {
        login_id: 7,
        provider: "openai".to_string(),
        token_saved: true,
        error: None,
    });
    assert!(
        h.app.login_modal.is_none(),
        "the switch transaction closed the modal"
    );
    assert!(
        h.app.model_selector.is_some(),
        "the post-login model picker opens to choose an entitled model"
    );
    // The subscription default was seeded as the model last used on `openai`, so
    // the session lands on a talkable model even without a picker choice.
    let seeded = hrdr_agent::model_for_provider(
        &hrdr_agent::ProviderName::new("openai"),
        &hrdr_agent::AgentConfig::default(),
    )
    .expect("a default model is recorded for openai after ChatGPT login");
    assert_eq!(seeded.model(), hrdr_agent::CHATGPT_DEFAULT_MODEL);
}

/// A failed (matching) browser login reports the error and closes the modal
/// without switching.
#[tokio::test]
async fn browser_login_failure_reports_and_closes() {
    let mut h = Harness::new(vec![]).await;
    h.app.login_modal = Some(crate::app::LoginModal::Authorizing {
        login_id: 3,
        provider: "openai".to_string(),
        label: "ChatGPT".to_string(),
    });
    h.app.on_browser_login(hrdr_app::BrowserLoginOutcome {
        login_id: 3,
        provider: "openai".to_string(),
        token_saved: false,
        error: Some("authorization was rejected".to_string()),
    });
    assert!(
        h.app.login_modal.is_none(),
        "a failed login closes the modal"
    );
    assert!(
        h.app
            .toasts
            .last_body()
            .is_some_and(|t| t.contains("login failed")),
        "the failure is reported to the user"
    );
}

/// A catalog load from a superseded generation (picker closed/reopened or
/// provider changed since it began) must not touch the current picker.
#[tokio::test]
async fn model_catalog_stale_generation_is_dropped() {
    let mut h = Harness::new(vec![]).await;
    h.app.model_gen = 5;
    h.app.model_selector = Some(crate::app::model_selector(vec![]));
    h.app.model_loading = true;
    h.app.apply_catalog_result(
        4, // an older generation
        vec![hrdr_agent::ChatGptModel {
            slug: "gpt-5.5".to_string(),
            label: "GPT-5.5".to_string(),
            context_window: Some(400_000),
            ..Default::default()
        }],
        hrdr_agent::CatalogSource::Fresh,
        None,
    );
    assert!(
        h.app.model_loading,
        "a stale result leaves loading untouched"
    );
    assert!(
        h.app.model_source.is_none(),
        "a stale result sets no source"
    );
}

/// A matching-generation catalog load merges the entitled rows into the open
/// picker and records the source.
#[tokio::test]
async fn model_catalog_matching_generation_merges_rows() {
    let mut h = Harness::new(vec![]).await;
    h.app.model_gen = 7;
    h.app.model_selector = Some(crate::app::model_selector(vec![]));
    h.app.model_loading = true;
    h.app.apply_catalog_result(
        7,
        vec![hrdr_agent::ChatGptModel {
            slug: "gpt-5.5".to_string(),
            label: "GPT-5.5".to_string(),
            context_window: Some(400_000),
            ..Default::default()
        }],
        hrdr_agent::CatalogSource::Fresh,
        None,
    );
    assert!(!h.app.model_loading, "loading cleared on a matching result");
    assert_eq!(h.app.model_source, Some(hrdr_agent::CatalogSource::Fresh));
    let sel = h.app.model_selector.as_ref().unwrap();
    assert!(
        sel.rows()
            .any(|c| c.provider == "openai" && c.model == "gpt-5.5"),
        "the entitled ChatGPT row is merged into the picker, under the CANONICAL \
         provider name every other row carries"
    );
}

/// The `/model` selector renders both columns (friendly model · provider),
/// narrows as you type into its fuzzy filter, and closes on Esc.
#[tokio::test]
async fn model_selector_renders_columns_filters_and_closes() {
    let mut h = Harness::new(vec![]).await;
    let choices = vec![
        hrdr_agent::ModelChoice {
            provider: "zen".into(),
            model: "claude-fable-5".into(),
            provider_label: "OpenCode Zen".into(),
            model_label: "Claude Fable 5.0".into(),
            context_window: None,
        },
        hrdr_agent::ModelChoice {
            provider: "go".into(),
            model: "deepseek-v4-pro".into(),
            provider_label: "OpenCode Go".into(),
            model_label: "DeepSeek V4 Pro".into(),
            context_window: None,
        },
    ];
    h.app.model_selector = Some(crate::app::model_selector(choices));

    let screen = h.render();
    assert!(screen.contains("Search"), "search line missing: {screen}");
    assert!(
        screen.contains("Claude Fable 5.0"),
        "model column: {screen}"
    );
    assert!(screen.contains("OpenCode Zen"), "provider column: {screen}");
    assert!(screen.contains("DeepSeek V4 Pro"), "second row: {screen}");

    // Typing filters to just the DeepSeek row (matches the model name).
    h.type_str("deepseek");
    let screen = h.render();
    assert!(
        screen.contains("DeepSeek V4 Pro"),
        "kept the match: {screen}"
    );
    assert!(
        !screen.contains("Claude Fable 5.0"),
        "filtered the non-match out: {screen}"
    );
    // Model left, provider right: on the row, the model precedes the provider.
    let row = screen
        .lines()
        .find(|l| l.contains("DeepSeek V4 Pro"))
        .expect("the DeepSeek row");
    let model_at = row.find("DeepSeek V4 Pro").expect("model on the row");
    let prov_at = row.find("OpenCode Go").expect("provider on the row");
    assert!(model_at < prov_at, "model is left of the provider: {row:?}");

    // Esc closes the modal.
    h.press(KeyCode::Esc);
    assert!(h.app.model_selector.is_none(), "Esc closes the selector");
    assert!(!h.render().contains("Search"), "modal is gone after Esc");
}

/// The `/resume` session picker mirrors the `/model` selector: columns
/// (id · name · age · cwd), fuzzy filter across all three text columns, and
/// Esc to close.
#[tokio::test]
async fn session_selector_renders_columns_filters_and_closes() {
    let mut h = Harness::new(vec![]).await;
    // A recent timestamp so the age cell reads "2m ago" (epoch 0 would render
    // a "20644d…" age too wide for the column and get truncated).
    let two_min_ago = (jiff::Timestamp::now().as_second() - 120) as u64;
    let meta = |id: &str, name: &str, cwd: &str| hrdr_app::SessionMeta {
        id: id.to_string(),
        name: name.to_string(),
        cwd: cwd.to_string(),
        updated: two_min_ago,
        model: None,
        path: std::path::PathBuf::from(format!("/tmp/{id}.json")),
        error: None,
    };
    h.app.session_selector = Some(crate::app::session_selector(vec![
        meta("fix-auth", "Fix the auth bug", "/home/u/api"),
        meta("tui-polish", "TUI polish pass", "/home/u/hrdr"),
    ]));

    let screen = h.render();
    assert!(screen.contains("Search"), "search line missing: {screen}");
    assert!(screen.contains("Enter resume"), "hint line: {screen}");
    assert!(screen.contains("fix-auth"), "id column: {screen}");
    assert!(screen.contains("Fix the auth bug"), "name column: {screen}");
    assert!(screen.contains("ago"), "age column: {screen}");
    assert!(screen.contains("/home/u/api"), "cwd column: {screen}");
    // The picker memoizes its rendered rows + widths per filter: this frame
    // populated the memo, and the typing below must move it, not be hidden
    // behind it (both halves pinned, so a memo that never hit — or never
    // invalidated — goes red).
    assert!(
        h.app
            .session_rows
            .as_ref()
            .is_some_and(|c| c.filter.is_empty()),
        "the picker memoized its rows for the unfiltered list"
    );

    // Column order on a row: id, name, age, cwd.
    let row = screen
        .lines()
        .find(|l| l.contains("fix-auth"))
        .expect("the fix-auth row");
    let id_at = row.find("fix-auth").unwrap();
    let name_at = row.find("Fix the auth bug").unwrap();
    let ts_at = row.find("ago").unwrap();
    let cwd_at = row.find("/home/u/api").unwrap();
    assert!(
        id_at < name_at && name_at < ts_at && ts_at < cwd_at,
        "columns ordered id·name·age·cwd: {row:?}"
    );

    // Typing filters (matches the cwd of the second session only).
    h.type_str("hrdr");
    let screen = h.render();
    assert!(screen.contains("tui-polish"), "kept the match: {screen}");
    assert!(
        !screen.contains("fix-auth"),
        "filtered the non-match out: {screen}"
    );
    assert!(
        h.app
            .session_rows
            .as_ref()
            .is_some_and(|c| c.filter == "hrdr"),
        "the memo follows the filter"
    );

    // Esc closes the modal.
    h.press(KeyCode::Esc);
    assert!(h.app.session_selector.is_none(), "Esc closes the picker");
    assert!(!h.render().contains("Search"), "modal is gone after Esc");
}

/// The `/theme` picker lists the baked-in themes, live-previews the highlight
/// (moving it swaps the app theme), and Esc restores the original theme.
#[tokio::test]
async fn theme_selector_previews_and_esc_restores() {
    let mut h = Harness::new(vec![]).await;
    let original_user = h.app.theme.user;

    h.submit("/theme").await;
    assert!(h.app.theme_selector.is_some(), "/theme opens the picker");
    let screen = h.render();
    for name in [
        "tokyonight",
        "catppuccin-mocha",
        "dracula",
        "gruvbox-dark",
        "nord",
        "claude",
        "codex",
        "opencode",
        "agy",
        "grok",
    ] {
        assert!(screen.contains(name), "{name} listed: {screen}");
    }
    assert!(screen.contains("built-in"), "source column: {screen}");

    // Filter down to dracula: the preview applies it immediately.
    h.type_str("dracula");
    assert_eq!(
        h.app.theme.user,
        ratatui::style::Color::Rgb(0x8b, 0xe9, 0xfd),
        "highlighted theme (dracula cyan) is live-previewed"
    );

    // Esc restores the theme that was in force when the picker opened.
    h.press(KeyCode::Esc);
    assert!(h.app.theme_selector.is_none(), "Esc closes the picker");
    assert_eq!(h.app.theme.user, original_user, "original theme restored");
}

/// `/effort` opens a picker of the model's own levels, "Default" on top,
/// highest effort first; picking a level sets + persists it, and picking
/// Default clears the override.
#[tokio::test]
async fn effort_picker_lists_levels_default_first_and_applies() {
    // Enter persists the pick — keep it away from the developer's real config.
    let _env = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    h.submit("/effort").await;
    assert!(h.app.effort_selector.is_some(), "/effort opens the picker");
    let screen = h.render();
    assert!(screen.contains("Default"), "Default row:\n{screen}");
    assert!(screen.contains("High"), "levels listed:\n{screen}");
    // Default is on top; "test-model" isn't in the catalog, so the fallback
    // ladder applies and High is the first real level.
    let d = screen.find("Default").unwrap();
    let hi = screen.find("High").unwrap();
    assert!(d < hi, "Default sorts above the levels");

    // Fuzzy filter + Enter applies the level. ("medium", not "med": the
    // subsequence filter would also keep Default via "the ModEl/proviDer".)
    h.type_str("medium");
    h.press(KeyCode::Enter);
    assert!(h.app.effort_selector.is_none(), "Enter closes the picker");
    // Effort is the agent's; it publishes it into the pane the frontend renders.
    let effort_of = |h: &Harness| h.app.panes.active_pane().effort.clone();
    for _ in 0..20 {
        if effort_of(&h).is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        h.app.sync_panes();
    }
    assert_eq!(effort_of(&h).as_deref(), Some("medium"));
    let screen = h.render();
    assert!(
        screen.contains("effort → Medium (medium)"),
        "confirmation line:\n{screen}"
    );

    // Reopen and pick Default: the override clears.
    h.submit("/effort").await;
    h.press(KeyCode::Enter); // Default is the first row
    for _ in 0..20 {
        if effort_of(&h).is_none() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        h.app.sync_panes();
    }
    assert_eq!(effort_of(&h), None, "Default clears the override");
}

/// Switch completion reaches the real event loop only after the agent lock is
/// released, so its autosave can copy the compacted authoritative history.
#[tokio::test]
async fn switched_identity_reaches_autosave_after_agent_unlock() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("compact summary".into())]).await;
    let outgoing_messages = {
        let mut agent = h.app.agent.lock().await;
        agent.push_user_note(format!(
            "oversized outgoing history {}",
            "x".repeat(200_000)
        ));
        agent.push_user_note("short tail");
        agent.messages_owned()
    };
    h.app.state_mut().messages = outgoing_messages;
    let pre_switch = h.app.state().messages.clone();
    // The window must leave room below its compaction trigger for the fixed
    // prompt and tool schemas; a 48k window is now too small for that fixed
    // cost, so no summary could bring the context under the trigger.
    h.app
        .apply_model_choice_for_test("deepseek", "test-model", Some(64_000));

    loop {
        let msg = h.rx.recv().await.expect("switch task posts completion");
        let completed = matches!(msg, TurnMsg::SwitchComplete(..));
        if completed {
            assert!(
                h.app.agent.try_lock().is_some(),
                "completion must not be posted while the agent lock is held"
            );
        }
        h.app.on_turn_msg(msg);
        if completed {
            break;
        }
    }

    let compacted = h.app.agent.lock().await.messages_owned();
    let compacted_json = serde_json::to_value(&compacted).unwrap();
    assert_ne!(
        compacted_json,
        serde_json::to_value(&pre_switch).unwrap(),
        "the switch prepared a compacted history"
    );
    assert_eq!(
        serde_json::to_value(&h.app.state().messages).unwrap(),
        compacted_json,
        "Identity autosave copied the post-compaction history"
    );
}

/// A rejected switch still persists the compaction call's billed usage. Completion
/// arrives after the usage event and after the agent rollback released its lock, so
/// autosave sees the accumulated counters and the original history together.
#[tokio::test]
async fn failed_model_switch_autosaves_billed_usage_with_rolled_back_history() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![MockReply::Text("summary".repeat(30_000))]).await;
    let original = {
        let mut agent = h.app.agent.lock().await;
        agent.push_user_note(format!(
            "oversized outgoing history {}",
            "x".repeat(200_000)
        ));
        agent.push_user_note("original short tail");
        agent.messages_owned()
    };
    h.app.state_mut().messages = original.clone();
    h.app.state_mut().usage = hrdr_app::SessionUsage {
        tokens_in: 100,
        tokens_out: 50,
        context_window: Some(1_000),
        ..Default::default()
    };
    h.app.publish_main_agent();
    h.app.autosave();
    h.save_drain().await;
    let id = h.app.state().id.clone().expect("seed session saved");
    let outgoing = h.app.state().model.clone();

    h.app
        .apply_model_choice_for_test("deepseek", "test-model", Some(40_000));
    h.settle_switch().await;
    h.save_drain().await;

    assert_eq!(h.app.state().model, outgoing);
    assert_eq!(h.app.agent.lock().await.model_ref(), &outgoing);
    assert_eq!(h.app.state().usage.tokens_in, 110);
    assert_eq!(h.app.state().usage.tokens_out, 55);
    assert_eq!(h.app.state().messages.len(), original.len());
    assert_eq!(
        h.app
            .state()
            .messages
            .last()
            .and_then(|message| message.content.as_deref()),
        Some("original short tail")
    );

    let saved = hrdr_app::Session::load(&h.app.current_cwd(), &id, true).unwrap();
    assert_eq!(saved.state.model, outgoing);
    assert_eq!(saved.state.usage.tokens_in, 110);
    assert_eq!(saved.state.usage.tokens_out, 55);
    assert_eq!(saved.state.messages.len(), original.len());
    assert_eq!(
        saved
            .state
            .messages
            .last()
            .and_then(|message| message.content.as_deref()),
        Some("original short tail")
    );
}

/// A switch whose outgoing compaction cannot buy any room reports failure without
/// letting the pane chrome run ahead of the unchanged agent identity.
#[tokio::test]
async fn failed_model_switch_keeps_the_outgoing_identity_chrome() {
    let _data_home = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    let outgoing = h.app.state().model.clone();
    h.app
        .apply_model_choice_for_test("deepseek", "test-model", Some(1));
    h.settle_switch().await;
    h.app.sync_panes();

    assert_eq!(h.app.state().model, outgoing);
    assert_eq!(h.app.agent.lock().await.model_ref(), &outgoing);
    assert!(
        h.app
            .toasts
            .history()
            .any(|toast| { toast.body.contains("compacted context is still") })
    );
}

/// The status bar names the effort in force. With no override — "Default" from
/// the `/effort` picker — it shows the provider's documented default instead of
/// dropping the effort section: a deepseek agent reads `high` even though
/// nothing was configured. A provider without a known default (`local`) keeps
/// the old behaviour, and an explicit override still wins over the default.
#[tokio::test]
async fn status_bar_shows_the_providers_default_effort_when_unset() {
    let _env = isolated_data_home();
    let mut h = Harness::native().await;

    // `local` has no documented default, so the bar shows no effort section.
    let screen = h.render();
    let row = line_index_of(&screen, "local://test-model").expect("model on the bar");
    assert!(
        !screen.lines().nth(row as usize).unwrap().contains("high"),
        "no effort section for a provider without a known default:\n{screen}"
    );

    // Move the agent onto deepseek (its documented default is "high") and let
    // the identity land — the chrome follows the agent, one message later.
    h.app
        .apply_model_choice_for_test("deepseek", "test-model", Some(u32::MAX));
    h.settle_switch().await;
    h.app.sync_panes();
    let screen = h.render();
    let row = line_index_of(&screen, "deepseek://test-model").expect("model on the bar");
    assert!(
        screen.lines().nth(row as usize).unwrap().contains("high"),
        "the provider's default effort shows on the bar:\n{screen}"
    );

    // An explicit override still wins over the default.
    h.submit("/effort").await;
    h.type_str("medium");
    h.press(KeyCode::Enter);
    for _ in 0..20 {
        if h.app.panes.active_pane().effort.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        h.app.sync_panes();
    }
    assert_eq!(h.app.panes.active_pane().effort.as_deref(), Some("medium"));
    h.app.sync_panes();
    let screen = h.render();
    let row = line_index_of(&screen, "deepseek://test-model").expect("model on the bar");
    let bar = screen.lines().nth(row as usize).unwrap();
    assert!(
        bar.contains("medium") && !bar.contains("high"),
        "the override wins over the default:\n{screen}"
    );
}

/// `/model` renders as the same full page and its `[X]` closes the picker — the
/// shared modal frame's click path, not a second one of its own.
#[tokio::test]
async fn model_selector_is_a_full_page_closed_by_its_close_button() {
    let mut h = Harness::new(vec![]).await;
    h.app.model_selector = Some(crate::app::model_selector(vec![hrdr_agent::ModelChoice {
        provider: "zen".into(),
        model: "claude-fable-5".into(),
        provider_label: "OpenCode Zen".into(),
        model_label: "Claude Fable 5.0".into(),
        context_window: None,
    }]));
    let screen = h.render();
    let row = screen
        .lines()
        .nth(1)
        .expect("the page's title row")
        .trim_end();
    assert!(row.ends_with("[X]"), "the close button is drawn: {row:?}");
    assert!(row.starts_with("┃ models"), "the page heading: {row:?}");

    let close = h.app.modal_close.expect("the page publishes its [X]");
    click_at(&mut h.app, close.x + 1, close.y);
    assert!(
        h.app.model_selector.is_none(),
        "clicking [X] closes the picker"
    );
    assert!(!h.render().contains("Search"), "the page is gone");
}

/// Following the focused agent's model: the theme a provider picks, made at
/// the harness's pinned truecolour depth.
fn theme_user(spec: &str) -> ratatui::style::Color {
    crate::theme::Theme::load(Some(spec), hrdr_app::ColorDepth::TrueColor).user
}

/// A finished sub-agent on `provider://model`, registered the way a delegated
/// run lands in the registry: releasable, so a test can watch the pane it is
/// focused on fall back to main once the release lands.
fn finished_subagent_entry(key: u64, provider: &str, model: &str) -> hrdr_agent::AgentEntry {
    hrdr_agent::AgentEntry {
        bg_id: Some(1),
        label: "explorer".to_string(),
        model: model.to_string(),
        provider: Some(provider.to_string()),
        delivered: true,
        ..subagent_entry(key, "call-1".to_string(), false)
    }
}

/// With `follow_model_theme` on, the theme is picked at startup: an explicit
/// `[model_themes]` rule for the launch model beats the configured `theme`,
/// and with no rule at all the configured `theme` stays — the harness launches
/// on `local://test-model`, which names no harness palette.
#[tokio::test]
async fn following_a_model_theme_applies_at_startup() {
    let h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| {
            ui.follow_model_theme = true;
            ui.theme = Some("nord".to_string());
            ui.model_themes
                .insert("local://test-model".to_string(), "dracula".to_string());
        },
    )
    .await;
    assert_eq!(
        h.app.theme.user,
        theme_user("dracula"),
        "the [model_themes] rule for the launch model is applied at startup"
    );

    let h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| {
            ui.follow_model_theme = true;
            ui.theme = Some("nord".to_string());
        },
    )
    .await;
    assert_eq!(
        h.app.theme.user,
        theme_user("nord"),
        "no rule and no provider palette keeps the configured theme"
    );
}

/// With `follow_model_theme` on, focusing a pane whose agent runs on another
/// provider wears that provider's harness theme, and focusing back restores the
/// configured one.
#[tokio::test]
async fn following_the_model_switches_the_theme_with_the_focus() {
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| ui.follow_model_theme = true,
    )
    .await;
    let configured = theme_user("");
    assert_eq!(h.app.theme.user, configured, "the default theme at launch");

    h.app
        .registry
        .register(finished_subagent_entry(1, "claude", "claude-sonnet-4"));
    h.app.sync_panes();
    assert_eq!(
        h.app.theme.user, configured,
        "still on main's pane: nothing moved yet"
    );

    h.app.focus_pane(hrdr_app::PaneId(1));
    assert_eq!(
        h.app.theme.user,
        theme_user("claude"),
        "the claude agent's pane wears the claude theme"
    );

    h.app.focus_pane(hrdr_app::PaneId::MAIN);
    assert_eq!(
        h.app.theme.user, configured,
        "focusing back to main restores the configured theme"
    );
}

/// With `follow_model_theme` off — the default — a focus change onto another
/// provider's agent leaves the theme alone.
#[tokio::test]
async fn following_off_leaves_the_theme_alone_on_focus_change() {
    let mut h = Harness::new(vec![]).await;
    assert!(!h.app.follow_model_theme, "off by default");
    let configured = h.app.theme.user;

    h.app
        .registry
        .register(finished_subagent_entry(1, "claude", "claude-sonnet-4"));
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(1));
    assert_eq!(
        h.app.theme.user, configured,
        "following is off, so the focus change changes nothing"
    );
}

/// A manual `/theme <spec>` pick stops following for the session — explicit
/// user intent wins over the automatic switch — says so, and the next focus
/// change does not undo the pick.
#[tokio::test]
async fn a_manual_theme_pick_stops_following_the_model() {
    let _env = isolated_data_home();
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| ui.follow_model_theme = true,
    )
    .await;
    h.app
        .registry
        .register(finished_subagent_entry(1, "claude", "claude-sonnet-4"));
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(1));
    assert_eq!(
        h.app.theme.user,
        theme_user("claude"),
        "following is on and picks the claude theme"
    );

    h.submit("/theme nord").await;
    assert_eq!(h.app.theme.user, theme_user("nord"), "the pick wins");
    assert!(
        !h.app.follow_model_theme,
        "a manual pick turns following off for the session"
    );
    let toasts: Vec<String> = h.app.toasts.history().map(|t| t.display_body()).collect();
    assert!(
        toasts.iter().any(|t| t.contains("following off")),
        "the reader is told following stopped: {toasts:?}"
    );

    // The next focus change does not take the screen back.
    h.app.focus_pane(hrdr_app::PaneId::MAIN);
    h.app.focus_pane(hrdr_app::PaneId(1));
    assert_eq!(
        h.app.theme.user,
        theme_user("nord"),
        "the pick outlives a focus change"
    );
}

/// A pane released under the reader is a focus change too: with following on,
/// the fall back to main — a sub-agent with no persisted transcript, so no
/// restored row to land on — wears main's theme again instead of keeping the
/// released agent's.
#[tokio::test]
async fn a_released_pane_falling_back_to_main_rethemes_when_following() {
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| ui.follow_model_theme = true,
    )
    .await;
    let configured = theme_user("");
    h.app
        .registry
        .register(finished_subagent_entry(1, "claude", "claude-sonnet-4"));
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(1));
    assert_eq!(
        h.app.theme.user,
        theme_user("claude"),
        "focused on the claude agent"
    );

    // The sub-agent is released while its pane is on screen. Its entry names
    // no transcript, so the fallback has no restored row to show and the pane
    // sync moves the focus to main.
    assert_eq!(
        h.app.registry.release(1, false),
        hrdr_agent::ReleaseOutcome::Released
    );
    h.app.sync_panes();
    assert_eq!(
        h.app.panes.active(),
        hrdr_app::PaneId::MAIN,
        "the focus fell back to main"
    );
    assert_eq!(
        h.app.theme.user, configured,
        "falling back to main wears main's (configured) theme again"
    );
}

/// The stop a manual pick asks for is for the session: a config reload that
/// still asks for following — the file, the env, a launch flag — does not turn
/// it back on behind the user's back.
#[tokio::test]
async fn a_config_reload_keeps_a_manual_pick_following_off() {
    let _env = isolated_data_home();
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| ui.follow_model_theme = true,
    )
    .await;
    // The file asks for following as well: what a `/reload` reads back.
    let path = hrdr_agent::config_file_path().expect("a private config path");
    std::fs::create_dir_all(path.parent().expect("the config has a directory"))
        .expect("the config directory is creatable");
    std::fs::write(&path, "follow_model_theme = true\n").expect("the config is written");

    h.app
        .registry
        .register(finished_subagent_entry(1, "claude", "claude-sonnet-4"));
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(1));
    assert_eq!(
        h.app.theme.user,
        theme_user("claude"),
        "following is on and picks the claude theme"
    );

    h.submit("/theme nord").await;
    assert!(!h.app.follow_model_theme, "the pick stops following");

    // A reload reads `follow_model_theme = true` from the file again.
    h.submit("/reload").await;
    let (ui, _) = hrdr_app::UiConfig::load_diagnosed();
    assert!(
        ui.follow_model_theme,
        "the reloaded config still asks for following"
    );
    assert!(
        !h.app.follow_model_theme,
        "the manual pick stopped it for the session, reload or not"
    );
    assert_eq!(
        h.app.theme.user,
        theme_user("nord"),
        "and the picked theme stays on screen"
    );

    // Nor does a focus change after the reload take the screen back.
    h.app.focus_pane(hrdr_app::PaneId::MAIN);
    h.app.focus_pane(hrdr_app::PaneId(1));
    assert_eq!(
        h.app.theme.user,
        theme_user("nord"),
        "the pick outlives the reload and a focus change"
    );
}

/// A manual pick in a session that was not following has nothing to stop: the
/// stop is not latched, so a config that later turns `follow_model_theme` on
/// takes effect at the next reload.
#[tokio::test]
async fn a_pick_with_following_off_does_not_block_a_later_follow() {
    let _env = isolated_data_home();
    let mut h = Harness::new(vec![]).await;
    assert!(!h.app.follow_model_theme, "off by default");
    let path = hrdr_agent::config_file_path().expect("a private config path");
    std::fs::create_dir_all(path.parent().expect("the config has a directory"))
        .expect("the config directory is creatable");
    std::fs::write(&path, "follow_model_theme = true\n").expect("the config is written");

    h.app
        .registry
        .register(finished_subagent_entry(1, "claude", "claude-sonnet-4"));
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(1));
    assert_eq!(
        h.app.theme.user,
        theme_user(""),
        "following is off: the focus change leaves the theme alone"
    );

    // A pick with nothing to stop: it applies, and says nothing about following.
    h.submit("/theme nord").await;
    assert_eq!(h.app.theme.user, theme_user("nord"), "the pick applies");
    let toasts: Vec<String> = h.app.toasts.history().map(|t| t.display_body()).collect();
    assert!(
        !toasts.iter().any(|t| t.contains("following off")),
        "nothing was stopped, so nothing is announced: {toasts:?}"
    );

    // The reload turns following on: the earlier pick stopped nothing.
    h.submit("/reload").await;
    assert!(
        h.app.follow_model_theme,
        "a session that was not following had no stop to latch"
    );
    assert_eq!(
        h.app.theme.user,
        theme_user("claude"),
        "the focused claude agent's theme follows on the reload"
    );
}

/// With `follow_model_theme` on, a `/model` switch onto another provider's model
/// re-themes on the spot: the focused agent's identity moved without a focus
/// change, and the theme lands with the switch.
#[tokio::test]
async fn following_the_model_rethemes_on_a_model_switch() {
    let _data_home = isolated_data_home();
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        offline_zen,
        |ui| ui.follow_model_theme = true,
    )
    .await;
    assert_eq!(
        h.app.theme.user,
        theme_user(""),
        "the configured theme at launch"
    );

    h.app
        .apply_model_choice_for_test("zen", "kimi-k2", Some(200_000));
    h.settle_switch().await;

    assert_eq!(
        h.app.active_model_ref().to_string(),
        "zen://kimi-k2",
        "the switch landed on the focused main pane"
    );
    assert_eq!(
        h.app.theme.user,
        theme_user("opencode"),
        "the switch itself re-themes — no focus change moved it"
    );
}

/// With `follow_model_theme` on, adopting a session on auto-resume re-themes on
/// the spot: the adopted session's identity is the focused agent's new identity,
/// with no focus change to carry the theme.
#[tokio::test]
async fn following_the_model_rethemes_on_an_auto_resume_adoption() {
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        offline_zen,
        |ui| ui.follow_model_theme = true,
    )
    .await;
    let saved = hrdr_app::SessionState {
        name: "resumed".into(),
        cwd: h.app.current_cwd(),
        model: "zen://kimi-k2".parse().unwrap(),
        base_url: OFFLINE_ENDPOINT.to_string(),
        messages: vec![hrdr_agent::Message::user("earlier")],
        usage: hrdr_app::SessionUsage {
            context_window: Some(200_000),
            ..Default::default()
        },
        ..Default::default()
    };

    h.app.auto_resume_state(saved, "resumed".to_string());

    assert_eq!(
        h.app.active_model_ref().to_string(),
        "zen://kimi-k2",
        "the adopted session's identity is on the focused pane"
    );
    assert_eq!(
        h.app.theme.user,
        theme_user("opencode"),
        "the adoption itself re-themes — no focus change moved it"
    );

    h.settle_switch().await;
    assert_eq!(
        h.app.theme.user,
        theme_user("opencode"),
        "the adoption's switch landing keeps the theme"
    );
}

/// With `follow_model_theme` off, neither a `/model` switch nor an auto-resume
/// adoption re-themes: a live `/theme` preview — a theme deliberately different
/// from the configured one — stays on screen through both.
#[tokio::test]
async fn following_off_rethemes_neither_on_a_switch_nor_on_an_adoption() {
    let _data_home = isolated_data_home();
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        offline_zen,
        |_| {},
    )
    .await;
    assert!(!h.app.follow_model_theme, "off by default");
    h.submit("/theme").await;
    h.type_str("dracula");
    let preview = h.app.theme.user;
    assert_ne!(
        preview,
        theme_user(""),
        "the preview differs from the configured theme"
    );

    h.app
        .apply_model_choice_for_test("zen", "kimi-k2", Some(200_000));
    h.settle_switch().await;
    assert_eq!(
        h.app.theme.user, preview,
        "a /model switch with following off leaves the theme alone"
    );

    let saved = hrdr_app::SessionState {
        name: "adopted".into(),
        cwd: h.app.current_cwd(),
        model: "zen://other-model".parse().unwrap(),
        base_url: OFFLINE_ENDPOINT.to_string(),
        usage: hrdr_app::SessionUsage {
            context_window: Some(200_000),
            ..Default::default()
        },
        ..Default::default()
    };
    h.app.auto_resume_state(saved, "adopted".to_string());
    assert_eq!(
        h.app.theme.user, preview,
        "an adoption with following off leaves the theme alone"
    );
    h.settle_switch().await;
    assert_eq!(
        h.app.theme.user, preview,
        "and so does the adoption's switch landing"
    );
}

/// An identity-unchanged chrome update — the same model written again, a
/// context window, or a usage count moving in the registry — re-themes nothing:
/// a live `/theme` preview stays on screen.
#[tokio::test]
async fn an_unchanged_model_identity_rethemes_nothing() {
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| ui.follow_model_theme = true,
    )
    .await;
    h.app
        .registry
        .register(finished_subagent_entry(1, "claude", "claude-sonnet-4"));
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(1));
    assert_eq!(
        h.app.theme.user,
        theme_user("claude"),
        "following the claude agent"
    );
    // A live preview stands in for any theme that is not what following would
    // pick: re-applying the focused theme would overwrite it.
    h.submit("/theme").await;
    h.type_str("dracula");
    let preview = h.app.theme.user;
    assert_ne!(
        preview,
        theme_user("claude"),
        "the preview differs from the followed theme"
    );

    // The same identity written again.
    h.app
        .set_active_model_ref("claude://claude-sonnet-4".parse().unwrap());
    assert_eq!(
        h.app.theme.user, preview,
        "the same model re-written is no identity change"
    );
    // An unrelated chrome field, and a usage count the pane sync carries into
    // the focused pane.
    h.app.set_active_context_window(Some(4321));
    h.app.registry.update(1, |e| e.usage.tokens_in += 7);
    h.app.sync_panes();
    assert_eq!(
        h.app.theme.user, preview,
        "unrelated field changes move no theme"
    );
}

/// The pane sync carries an agent-published identity change into the focused
/// pane (`Agent::publish_chrome` writes the registry; the next sync refreshes
/// the pane from it): with following on, the theme moves with it, no focus
/// change needed.
#[tokio::test]
async fn following_the_model_rethemes_when_the_sync_brings_a_new_identity() {
    let mut h = Harness::build_with_ui(
        vec![],
        50,
        hrdr_tools::SandboxMode::None,
        false,
        |_| {},
        |ui| ui.follow_model_theme = true,
    )
    .await;
    h.app
        .registry
        .register(finished_subagent_entry(1, "claude", "claude-sonnet-4"));
    h.app.sync_panes();
    h.app.focus_pane(hrdr_app::PaneId(1));
    assert_eq!(
        h.app.theme.user,
        theme_user("claude"),
        "following the focused claude agent"
    );

    h.app.registry.update(1, |e| {
        e.model = "kimi-k2".to_string();
        e.provider = Some("zen".to_string());
    });
    h.app.sync_panes();

    assert_eq!(
        h.app.active_model_ref().to_string(),
        "zen://kimi-k2",
        "the sync brought the new identity onto the focused pane"
    );
    assert_eq!(
        h.app.theme.user,
        theme_user("opencode"),
        "the synced identity re-themes without a focus change"
    );
}
